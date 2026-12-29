//! Independent, fixed-seed Balancer differential checks.
//!
//! The routines in this file intentionally repeat the Solidity integer
//! operation order.  They do not call any `src` math routine.  StableMath is
//! entirely integer arithmetic. WeightedMath uses the contract's documented
//! `powUp` allowance `ceil(raw*1e4/ONE)+1`, which is about 1e-14 relative.

use num_bigint::{BigInt, Sign};
use num_traits::{One, Zero};

use super::{Rng, N};

const ONE_U: u64 = 1_000_000_000_000_000_000;

fn one() -> N {
    N::from(ONE_U)
}
fn ceil(a: &N, b: &N) -> N {
    if a.is_zero() {
        N::zero()
    } else {
        (a - N::one()) / b + N::one()
    }
}
fn fee_up(amount: &N, fee: &N) -> N {
    ceil(&(amount * fee), &one())
}
fn stable_reverse_bound(b: [&N; 2], s: [&N; 2], amp: &N, forward: bool) -> N {
    let i = usize::from(!forward);
    let j = 1 - i;
    let xi = b[i] * s[i] / one();
    let xj = b[j] * s[j] / one();
    // The StableMath quadratic derivative is bounded by A*n times the
    // normalized reserve ratio. One raw input atom therefore moves at most
    // this many raw output atoms. Two Newton +/-1 units and four ceil/floor
    // boundaries cover the reverse GIVEN_OUT/GIVEN_IN discrepancy.
    let slope = amp * 2u8 * (&xi + &xj) / xi + 1u8;
    ceil(&(s[i] * slope), s[j]) + 6u8
}
fn scale(decimals: u32) -> N {
    N::from(10u8).pow(36 - decimals)
}

fn invariant(amp: &N, x: &[N; 2]) -> N {
    let precision = N::from(1000u32);
    let ann = amp * 2u32;
    let sum = &x[0] + &x[1];
    let mut d = sum.clone();
    for _ in 0..255 {
        let mut p = d.clone();
        p = &p * &d / (&x[0] * 2u32);
        p = &p * &d / (&x[1] * 2u32);
        let next = (&ann * &sum / &precision + &p * 2u32) * &d
            / ((&ann - &precision) * &d / &precision + &p * 3u32);
        let done = if next >= d {
            &next - &d <= N::one()
        } else {
            &d - &next <= N::one()
        };
        d = next;
        if done {
            break;
        }
    }
    d
}

fn token_balance(amp: &N, x: &[N; 2], d: &N, out: usize) -> N {
    let precision = N::from(1000u32);
    let ann = amp * 2u32;
    // This is the same multiplication sequence as StableMath's P_D.
    let p = (&x[0] * 2u32) * &x[1] * 2u32 / d;
    let sum = &x[1 - out];
    let c = ceil(&(d * d), &(&ann * &p)) * &precision * &x[out];
    let b = sum + &(d / &ann * &precision);
    let mut y = ceil(&(d * d + &c), &(d + &b));
    for _ in 0..255 {
        let next = ceil(&(&y * &y + &c), &(&y * 2u32 + &b - d));
        let done = if next >= y {
            &next - &y <= N::one()
        } else {
            &y - &next <= N::one()
        };
        y = next;
        if done {
            break;
        }
    }
    y
}

#[derive(Debug, Clone)]
struct StableRef {
    out: N,
    input: N,
    next: [N; 2],
    fee: N,
}

fn stable_in(b: [&N; 2], amp: &N, s: [&N; 2], fee: &N, input: &N, forward: bool) -> StableRef {
    let i = usize::from(!forward);
    let j = 1 - i;
    let charged = fee_up(input, fee);
    let net = input - &charged;
    let mut x = [b[0] * s[0] / one(), b[1] * s[1] / one()];
    let d = invariant(amp, &x);
    x[i] += &net * s[i] / one();
    let y = token_balance(amp, &x, &d, j);
    if x[j] <= y.clone() + N::one() {
        return StableRef {
            out: N::zero(),
            input: input.clone(),
            next: [b[0].clone(), b[1].clone()],
            fee: charged,
        };
    }
    let out_scaled = &x[j] - &y - N::one();
    let out = &out_scaled * one() / s[j];
    let mut next = [b[0].clone(), b[1].clone()];
    next[i] += input;
    next[j] -= &out;
    StableRef {
        out,
        input: input.clone(),
        next,
        fee: charged,
    }
}

fn stable_out(b: [&N; 2], amp: &N, s: [&N; 2], fee: &N, output: &N, forward: bool) -> StableRef {
    let i = usize::from(!forward);
    let j = 1 - i;
    let mut x = [b[0] * s[0] / one(), b[1] * s[1] / one()];
    let d = invariant(amp, &x);
    x[j] -= output * s[j] / one();
    let y = token_balance(amp, &x, &d, i);
    let net = (&y - &((b[i] * s[i]) / one())) + N::one();
    let net_raw = ceil(&(&net * one()), s[i]);
    let gross = ceil(&(&net_raw * one()), &(one() - fee));
    let mut next = [b[0].clone(), b[1].clone()];
    next[i] += &gross;
    next[j] -= output;
    StableRef {
        out: output.clone(),
        input: gross.clone(),
        next,
        fee: &gross - &net_raw,
    }
}

// Independent arbitrary-precision log/exp.  This Q=1e24 integer series is
// separate from the production log-exp table and does not use floating point.
const LOG_SCALE: u128 = 1_000_000_000_000_000_000_000_000;
const LN_TWO: i128 = 693_147_180_559_945_309_417_232;
fn ln_fixed(x: &N) -> BigInt {
    let q = BigInt::from(LOG_SCALE);
    let one_i = BigInt::from(ONE_U);
    let mut m = BigInt::from(x.clone());
    let mut k = 0i128;
    while m < one_i {
        m *= 2;
        k -= 1;
    }
    while m >= &one_i * 2 {
        m /= 2;
        k += 1;
    }
    let z = (&m - &one_i) * &q / (&m + &one_i);
    let z2 = &z * &z / &q;
    let mut term = z.clone();
    let mut sum = z;
    for n in (3u64..=201).step_by(2) {
        term = &term * &z2 / &q;
        sum += &term / n;
    }
    sum * 2 + BigInt::from(k * LN_TWO)
}
fn exp_fixed(y: &BigInt) -> N {
    let q = BigInt::from(LOG_SCALE);
    let mut v = y.clone();
    let negative = v.sign() == Sign::Minus;
    if negative {
        v = -v;
    }
    let mut term = q.clone();
    let mut sum = q.clone();
    for n in 1u64..=256 {
        term = &term * &v / &q / n;
        if term.is_zero() {
            break;
        }
        sum += &term;
    }
    let one_i = BigInt::from(ONE_U);
    let result = sum * &one_i / q;
    if negative {
        (&one_i * &one_i / result).to_biguint().unwrap_or_default()
    } else {
        result.to_biguint().unwrap_or_default()
    }
}
fn log_pow(base: &N, exponent: &N) -> N {
    let y = ln_fixed(base) * BigInt::from(exponent.clone()) / BigInt::from(ONE_U);
    exp_fixed(&y)
}
fn power_approx(base: &N, wi: &N, wj: &N) -> N {
    log_pow(base, &(wi * one() / wj))
}

// Q=1e24 bounds each division at 1e-24. With 101 log and 256 exp terms,
// tails stay below 1e-18 on the admitted range. Exponent amplification below
// 100 and Q=1e18 conversion leave 1024 raw units for tails and floors.
const SERIES_ERROR_RAW: u64 = 1024;

fn mul_up(a: &N, b: &N) -> N {
    let product = a * b;
    if product.is_zero() {
        product
    } else {
        (&product - 1u8) / one() + 1u8
    }
}

fn pow_up_reference(base: &N, raw: &N, exponent: &N) -> N {
    if exponent == &one() {
        base.clone()
    } else if exponent == &(&one() * 2u8) {
        mul_up(base, base)
    } else if exponent == &(&one() * 4u8) {
        let square = mul_up(base, base);
        mul_up(&square, &square)
    } else {
        raw + ceil(&(raw * 10_000u32), &one()) + 1u8
    }
}

fn pow_error_bound(_reference_power: &N, _exponent: &N) -> N {
    // The reference and production both add the contract's 1e-14 allowance.
    // Only the independent Q=1e24 log/exp truncation remains here.  Four raw
    // units cover the two fixed-point multiplications and their final floor.
    N::from(SERIES_ERROR_RAW + 4)
}

fn weighted_exact_in_bound(balance_out: &N, scale_out: &N, reference_power: &N, exponent: &N) -> N {
    let power_error = pow_error_bound(reference_power, exponent);
    let scaled = ceil(&(balance_out * &power_error), &one()) + 1u8;
    ceil(&(scaled * one()), scale_out) + 1u8
}

fn weighted_replay_bound(
    balance_in: &N,
    balance_out: &N,
    scale_out: &N,
    weight_in: &N,
    weight_out: &N,
    reference_power: &N,
) -> N {
    // GIVEN_OUT and GIVEN_IN each invoke powUp independently. Their reverse
    // comparison therefore retains the contract allowance in addition to the
    // narrow series and fixed-point bound used for a single quote.
    let allowance = ceil(&(reference_power * 10_000u32), &one()) + 1u8;
    // The inverse path has two independently rounded bases and one
    // ceil-versus-floor exponent unit. Sixty-four allowance units cover the
    // two power evaluations, exponent amplification and the divUp atom floors.
    let power_error = allowance * 64u8 + SERIES_ERROR_RAW + 16u8;
    let scaled = ceil(&(balance_out * power_error), &one()) + 1u8;
    let spot = ceil(
        &(balance_out * weight_in * &one()),
        &(balance_in * weight_out),
    );
    // Scaling factors cancel in the raw-atom spot derivative. The final 16
    // atoms cover the two scale divUps and fee gross-up ceilings.
    ceil(&(scaled * one()), scale_out) + spot + 16u8
}

fn weighted_exact_out_bound(
    balance_in: &N,
    scale_in: &N,
    fee: &N,
    reference_power: &N,
    exponent: &N,
) -> N {
    let power_error = pow_error_bound(reference_power, exponent);
    // Each of GIVEN_OUT's three divUp operations contributes one numerator
    // atom. Propagating the power error through them gives this raw-input
    // bound, including the fee gross-up.
    let scaled = ceil(&(balance_in * &power_error), &one()) + 1u8;
    let net = ceil(&(scaled * one()), scale_in) + 1u8;
    ceil(&(net * one()), &(one() - fee)) + 64u8
}

#[derive(Debug, Clone)]
struct WeightedRef {
    out: N,
    input: N,
    fee: N,
    power: N,
    exponent: N,
    raw_out: N,
    raw_input: N,
}

fn weighted_in(
    b: [&N; 2],
    s: [&N; 2],
    w: [&N; 2],
    fee: &N,
    input: &N,
    forward: bool,
) -> WeightedRef {
    let i = usize::from(!forward);
    let j = 1 - i;
    let charged = fee_up(input, fee);
    let net = input - &charged;
    let x = [b[0] * s[0] / one(), b[1] * s[1] / one()];
    let amount = &net * s[i] / one();
    let base = ceil(&(&x[i] * one()), &(&x[i] + &amount));
    let exponent = w[i] * one() / w[j];
    let raw_power = power_approx(&base, w[i], w[j]);
    let p = pow_up_reference(&base, &raw_power, &exponent);
    // WeightedMath itself maps powUp >= 1 to a zero complement.
    let complement = if p >= one() { N::zero() } else { &one() - &p };
    let out_scaled = &x[j] * complement / one();
    let out = &out_scaled * one() / s[j];
    let raw_complement = if raw_power >= one() {
        N::zero()
    } else {
        &one() - &raw_power
    };
    let raw_out = (&x[j] * raw_complement / one()) * one() / s[j];
    let mut next = [b[0].clone(), b[1].clone()];
    next[i] += input;
    next[j] -= &out;
    WeightedRef {
        out,
        input: input.clone(),
        fee: charged,
        power: p,
        exponent,
        raw_out,
        raw_input: input.clone(),
    }
}

fn weighted_out(
    b: [&N; 2],
    s: [&N; 2],
    w: [&N; 2],
    fee: &N,
    output: &N,
    forward: bool,
) -> WeightedRef {
    let i = usize::from(!forward);
    let j = 1 - i;
    let x = [b[0] * s[0] / one(), b[1] * s[1] / one()];
    let amount = output * s[j] / one();
    let base = ceil(&(&x[j] * one()), &(&x[j] - &amount));
    let exponent = ceil(&(w[j] * one()), w[i]);
    let raw_power = log_pow(&base, &exponent);
    let p = pow_up_reference(&base, &raw_power, &exponent);
    // A rounded reference root can land one unit below one.  The contract
    // rejects that case, while the reference keeps the conservative boundary
    // at zero so constructing a rejected sample never panics.
    let excess = if p >= one() { &p - &one() } else { N::zero() };
    let scaled = &x[i] * excess / one();
    let net = ceil(&(&scaled * one()), s[i]);
    let gross = ceil(&(&net * one()), &(one() - fee));
    let raw_excess = if raw_power >= one() {
        &raw_power - &one()
    } else {
        N::zero()
    };
    let raw_net = ceil(&(&x[i] * raw_excess), s[i]);
    let raw_input = ceil(&(&raw_net * one()), &(one() - fee));
    let mut next = [b[0].clone(), b[1].clone()];
    next[i] += &gross;
    next[j] -= output;
    WeightedRef {
        out: output.clone(),
        input: gross.clone(),
        fee: &gross - &net,
        power: p,
        exponent,
        raw_out: output.clone(),
        raw_input,
    }
}

fn weighted_in_error(
    b: [&N; 2],
    s: [&N; 2],
    fee: &N,
    input: &N,
    forward: bool,
    reference_out: &N,
) -> Option<&'static str> {
    let i = usize::from(!forward);
    let scaled = b[i] * s[i] / one();
    let net = input - fee_up(input, fee);
    let amount = net * s[i] / one();
    if amount > scaled * 300_000_000_000_000_000u64 / one() {
        Some("WEIGHTED_MAX_IN_RATIO")
    } else if reference_out.is_zero() {
        Some("INSUFFICIENT_OUTPUT")
    } else {
        None
    }
}

fn weighted_out_error(b: [&N; 2], s: [&N; 2], output: &N, forward: bool) -> Option<&'static str> {
    let j = usize::from(forward);
    let scaled = output * s[j] / one();
    let balance = b[j] * s[j] / one();
    if scaled > balance.clone() * 300_000_000_000_000_000u64 / one() {
        Some("BALANCER_MULTI_MAX_OUT_RATIO")
    } else if scaled >= balance {
        Some("INSUFFICIENT_LIQUIDITY")
    } else {
        None
    }
}

fn reserve(rng: &mut Rng, decimals: u32) -> N {
    let unit = N::from(10u8).pow(decimals);
    // 1..100x imbalance, while keeping normalized balances in a comfortable
    // uint112 range for every supported decimal scale.
    unit * (1_000_000u64 + rng.next() % 99_000_000u64)
}
fn amount(rng: &mut Rng, b: &N) -> N {
    rng.fraction(b)
}
fn decimals(rng: &mut Rng) -> u32 {
    [6, 8, 18][(rng.next() % 3) as usize]
}
fn fee(rng: &mut Rng) -> N {
    N::from(1_000_000_000_000u64 + rng.next() % 99_000_000_000_000_000u64)
}
fn amp(rng: &mut Rng) -> N {
    N::from(1_000u64 + rng.next() % 4_999_001u64)
}

#[test]
fn balancer_stable_random_exact_in_and_exact_out() {
    let mut rng = Rng(0x8d12_4aa1_0f39_3c71);
    let mut in_ok = 0usize;
    let mut out_ok = 0usize;
    let mut rejected = 0usize;
    let mut attempts = 0usize;
    while (in_ok < 200 || out_ok < 200) && attempts < 600 {
        attempts += 1;
        let d0 = decimals(&mut rng);
        let d1 = decimals(&mut rng);
        let b0 = reserve(&mut rng, d0);
        let b1 = reserve(&mut rng, d1);
        let s0 = scale(d0);
        let s1 = scale(d1);
        let a = amp(&mut rng);
        let f = fee(&mut rng);
        let forward = rng.next() & 1 == 0;
        let b = [&b0, &b1];
        let s = [&s0, &s1];
        if in_ok < 224 {
            let x = amount(&mut rng, b[usize::from(!forward)]);
            let rr = stable_in(b, &a, s, &f, &x, forward);
            if rr.out.is_zero() {
                let error =
                    xone_protocol_math::balancer_stable::quote_exact_in(b, &a, s, &f, &x, forward)
                        .unwrap_err();
                assert_eq!(error.0, "INSUFFICIENT_OUTPUT");
                rejected += 1;
                continue;
            }
            match xone_protocol_math::balancer_stable::quote_exact_in(b, &a, s, &f, &x, forward) {
                Ok(q) => {
                    assert_eq!(q.amount_out, rr.out);
                    assert_eq!(q.next_balances, rr.next);
                    assert_eq!(rr.fee, fee_up(&x, &f), "stable fee ceil");
                    // StableMath is static.  A split swap cannot improve on
                    // one swap, apart from the one-atom integer floors.
                    let half = &x / 2u32;
                    if !half.is_zero() {
                        let first = xone_protocol_math::balancer_stable::quote_exact_in(
                            b, &a, s, &f, &half, forward,
                        );
                        if let Ok(first) = first {
                            let second = xone_protocol_math::balancer_stable::quote_exact_in(
                                [&first.next_balances[0], &first.next_balances[1]],
                                &a,
                                s,
                                &f,
                                &(x - &half),
                                forward,
                            );
                            if let Ok(second) = second {
                                assert!(first.amount_out + second.amount_out <= q.amount_out);
                            }
                        }
                    }
                    in_ok += 1;
                }
                Err(e) => {
                    panic!(
                        "stable ExactIn reference output was nonzero but production rejected: {e:?}"
                    );
                }
            }
        }
        if out_ok < 224 {
            let y = amount(&mut rng, b[usize::from(forward)]);
            let rr = stable_out(b, &a, s, &f, &y, forward);
            let scaled_out = &y * s[usize::from(forward)] / one();
            let balance_out = b[usize::from(forward)] * s[usize::from(forward)] / one();
            let expected_error = (scaled_out >= balance_out).then_some("INSUFFICIENT_LIQUIDITY");
            match xone_protocol_math::balancer_stable::quote_exact_out(b, &a, s, &f, &y, forward) {
                Ok(q) => {
                    assert!(
                        expected_error.is_none(),
                        "stable ExactOut accepted input expected rejection {:?}",
                        expected_error
                    );
                    // StableQuote has no fee field. `rr` computes the
                    // independent gross/net fee split, and amount_in plus the
                    // complete raw poststate together verify that split.
                    assert_eq!(q.amount_in, rr.input, "stable exact-out input");
                    assert_eq!(q.next_balances, rr.next);
                    let replay = xone_protocol_math::balancer_stable::quote_exact_in(
                        b,
                        &a,
                        s,
                        &f,
                        &q.amount_in,
                        forward,
                    );
                    let replay_out = match replay {
                        Ok(q) => q.amount_out,
                        Err(error) => {
                            assert_eq!(error.0, "INSUFFICIENT_OUTPUT");
                            N::zero()
                        }
                    };
                    let reverse_delta = if replay_out >= y {
                        &replay_out - &y
                    } else {
                        &y - &replay_out
                    };
                    let reverse_bound = stable_reverse_bound(b, s, &a, forward);
                    assert!(
                        reverse_delta <= reverse_bound,
                        "stable reverse delta={reverse_delta} bound={reverse_bound} target={y} amount_in={} scale_out={} balance_in={} balance_out={}",
                        q.amount_in,
                        s[usize::from(forward)],
                        b[usize::from(!forward)],
                        b[usize::from(forward)]
                    );
                    out_ok += 1;
                }
                Err(e) => {
                    assert_eq!(Some(e.0.as_str()), expected_error);
                }
            }
        }
    }
    assert!(
        in_ok >= 200 && out_ok >= 200 && attempts < 600,
        "stable valid samples in={in_ok} out={out_ok}"
    );
    eprintln!("Balancer stable rejected={rejected}");
}

#[test]
fn balancer_weighted_random_exact_in_and_exact_out() {
    let mut rng = Rng(0x4c67_2d88_19af_03e1);
    let mut in_ok = 0usize;
    let mut out_ok = 0usize;
    let mut rejected = 0usize;
    let mut max_in_rejected = 0usize;
    let mut max_out_rejected = 0usize;
    let mut attempts = 0usize;
    while (in_ok < 200 || out_ok < 200) && attempts < 1_000 {
        attempts += 1;
        let d0 = decimals(&mut rng);
        let d1 = decimals(&mut rng);
        let b0 = reserve(&mut rng, d0);
        let b1 = reserve(&mut rng, d1);
        let s0 = scale(d0);
        let s1 = scale(d1);
        let f = fee(&mut rng);
        let forward = rng.next() & 1 == 0;
        let w0 = one() / 100u32 * (1u32 + (rng.next() % 99) as u32);
        let w1 = one() - &w0;
        let b = [&b0, &b1];
        let s = [&s0, &s1];
        let w = [&w0, &w1];
        if in_ok < 224 {
            let x = if attempts <= 40 {
                b[usize::from(!forward)] * 40u8 / 100u8
            } else {
                amount(&mut rng, b[usize::from(!forward)])
            };
            let rr = weighted_in(b, s, w, &f, &x, forward);
            let expected_error = weighted_in_error(b, s, &f, &x, forward, &rr.out);
            match xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                b, s, w, &f, &x, forward,
            ) {
                Ok(q) => {
                    if let Some(error) = expected_error {
                        let narrow = weighted_exact_in_bound(
                            &(b[1 - usize::from(!forward)] * s[1 - usize::from(!forward)] / one()),
                            s[1 - usize::from(!forward)],
                            &rr.power,
                            &rr.exponent,
                        );
                        assert!(
                            rr.out <= narrow && error == "INSUFFICIENT_OUTPUT",
                            "weighted ExactIn accepted input expected rejection {error}"
                        );
                    }
                    let delta = if q.amount_out >= rr.out {
                        &q.amount_out - &rr.out
                    } else {
                        &rr.out - &q.amount_out
                    };
                    let i = usize::from(!forward);
                    let j = 1 - i;
                    let bound = weighted_exact_in_bound(
                        &(b[j] * s[j] / one()),
                        s[j],
                        &rr.power,
                        &rr.exponent,
                    );
                    assert!(
                        delta <= bound,
                        "weighted exact-in delta={delta} bound={bound} q={} ref={} raw={} power={} exp={}",
                        q.amount_out,
                        rr.out,
                        rr.raw_out,
                        rr.power,
                        rr.exponent
                    );
                    assert!(
                        q.amount_out <= rr.raw_out + bound,
                        "powUp exact-in direction exceeded raw reference"
                    );
                    assert_eq!(
                        q.next_balances[usize::from(!forward)],
                        b[usize::from(!forward)] + &x
                    );
                    assert_eq!(
                        q.next_balances[1 - usize::from(!forward)],
                        b[1 - usize::from(!forward)] - &q.amount_out
                    );
                    assert_eq!(fee_up(&x, &f), rr.fee);
                    let half = &x / 2u32;
                    if !half.is_zero() {
                        if let Ok(first) =
                            xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                                b, s, w, &f, &half, forward,
                            )
                        {
                            if let Ok(second) =
                                xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                                    [&first.next_balances[0], &first.next_balances[1]],
                                    s,
                                    w,
                                    &f,
                                    &(x - &half),
                                    forward,
                                )
                            {
                                assert!(first.amount_out + second.amount_out <= q.amount_out);
                            }
                        }
                    }
                    in_ok += 1;
                }
                Err(e) => {
                    let narrow = weighted_exact_in_bound(
                        &(b[1 - usize::from(!forward)] * s[1 - usize::from(!forward)] / one()),
                        s[1 - usize::from(!forward)],
                        &rr.power,
                        &rr.exponent,
                    );
                    if expected_error != Some("WEIGHTED_MAX_IN_RATIO")
                        && !rr.out.is_zero()
                        && rr.out <= narrow
                    {
                        assert_eq!(e.0, "INSUFFICIENT_OUTPUT");
                    } else {
                        assert_eq!(Some(e.0.as_str()), expected_error);
                    }
                    if expected_error == Some("WEIGHTED_MAX_IN_RATIO") {
                        max_in_rejected += 1;
                    }
                    rejected += 1;
                }
            }
        }
        if out_ok < 224 {
            let y = if attempts <= 40 {
                b[usize::from(forward)] * 31u8 / 100u8
            } else {
                amount(&mut rng, b[usize::from(forward)])
            };
            let rr = weighted_out(b, s, w, &f, &y, forward);
            let expected_error = weighted_out_error(b, s, &y, forward);
            match xone_protocol_math::balancer_weighted::quote_exact_out_weighted(
                b, s, w, &f, &y, forward,
            ) {
                Ok(q) => {
                    if let Some(error) = expected_error {
                        panic!("weighted ExactOut accepted input expected rejection {error}");
                    }
                    // WeightedQuote likewise exposes no fee amount.  The
                    // independent FixedPoint fee is included in rr.input and
                    // is checked through the gross input and both Vault sides.
                    let delta = if q.amount_in >= rr.input {
                        &q.amount_in - &rr.input
                    } else {
                        &rr.input - &q.amount_in
                    };
                    let i = usize::from(!forward);
                    let input_bound = weighted_exact_out_bound(
                        &(b[i] * s[i] / one()),
                        s[i],
                        &f,
                        &rr.power,
                        &rr.exponent,
                    );
                    assert!(
                        delta <= input_bound,
                        "weighted exact-out delta={delta} bound={input_bound}"
                    );
                    assert!(
                        &q.amount_in + &input_bound >= rr.raw_input,
                        "powUp exact-out direction fell below raw reference"
                    );
                    assert_eq!(
                        q.next_balances[usize::from(!forward)],
                        b[usize::from(!forward)] + &q.amount_in
                    );
                    assert_eq!(
                        q.next_balances[1 - usize::from(!forward)],
                        b[1 - usize::from(!forward)] - &y
                    );
                    let replay = xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                        b,
                        s,
                        w,
                        &f,
                        &q.amount_in,
                        forward,
                    );
                    if let Ok(replayed) = &replay {
                        let reverse_delta = if replayed.amount_out >= y {
                            &replayed.amount_out - &y
                        } else {
                            &y - &replayed.amount_out
                        };
                        let reverse_bound = weighted_replay_bound(
                            b[usize::from(!forward)],
                            b[1 - usize::from(!forward)],
                            s[1 - usize::from(!forward)],
                            w[usize::from(!forward)],
                            w[1 - usize::from(!forward)],
                            &rr.power,
                        );
                        assert!(
                            reverse_delta <= reverse_bound,
                            "reverse delta={reverse_delta} bound={reverse_bound} target={y} input={} power={} exp={}",
                            q.amount_in,
                            rr.power,
                            rr.exponent
                        );
                    } else {
                        assert!(matches!(
                            replay.unwrap_err().0.as_str(),
                            "WEIGHTED_MAX_IN_RATIO" | "INSUFFICIENT_OUTPUT"
                        ));
                    }
                    out_ok += 1;
                }
                Err(e) => {
                    assert_eq!(Some(e.0.as_str()), expected_error);
                    if expected_error == Some("BALANCER_MULTI_MAX_OUT_RATIO") {
                        max_out_rejected += 1;
                    }
                    rejected += 1;
                }
            }
        }
    }
    assert!(
        in_ok >= 200 && out_ok >= 200 && attempts < 1_000,
        "weighted valid samples in={in_ok} out={out_ok}"
    );
    assert!(
        max_in_rejected >= 30,
        "weighted max-in rejects={max_in_rejected}"
    );
    assert!(
        max_out_rejected >= 30,
        "weighted max-out rejects={max_out_rejected}"
    );
    eprintln!(
        "Balancer weighted rejected={rejected} max_in={max_in_rejected} max_out={max_out_rejected}"
    );
}

#[test]
fn balancer_weighted_ratio_boundaries_all_decimals_and_directions() {
    let fee = N::zero();
    let half = one() / 2u8;
    let weights = [&half, &half];
    for decimals in [6u32, 8, 18] {
        let reserve = N::from(1_000_000u64) * N::from(10u8).pow(decimals);
        let scaling = scale(decimals);
        let balances = [&reserve, &reserve];
        let scales = [&scaling, &scaling];
        for forward in [true, false] {
            let input = &reserve * 3u8 / 10u8;
            let accepted = xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                balances, scales, weights, &fee, &input, forward,
            )
            .unwrap_or_else(|e| {
                panic!("exact-in 30% boundary rejected d={decimals} f={forward}: {e:?}")
            });
            assert!(accepted.amount_out > N::zero());
            let over = input + 1u8;
            let error = xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                balances, scales, weights, &fee, &over, forward,
            )
            .unwrap_err();
            assert_eq!(error.0, "WEIGHTED_MAX_IN_RATIO");

            let output = &reserve * 3u8 / 10u8;
            let accepted_out = xone_protocol_math::balancer_weighted::quote_exact_out_weighted(
                balances, scales, weights, &fee, &output, forward,
            )
            .unwrap_or_else(|e| {
                panic!("exact-out 30% boundary rejected d={decimals} f={forward}: {e:?}")
            });
            assert!(accepted_out.amount_in > N::zero());
            let over_output = output + 1u8;
            let error = xone_protocol_math::balancer_weighted::quote_exact_out_weighted(
                balances,
                scales,
                weights,
                &fee,
                &over_output,
                forward,
            )
            .unwrap_err();
            assert_eq!(error.0, "BALANCER_MULTI_MAX_OUT_RATIO");
        }
    }
}

#[test]
fn balancer_stable_native_exact_out_rounding_is_explicit() {
    // This fixed sample records the directional difference between the
    // contract's independent GIVEN_OUT and GIVEN_IN integer solvers.
    let b = [N::from(10u64).pow(21), N::from(10u64).pow(21)];
    let s0 = one();
    let s1 = one();
    let s = [&s0, &s1];
    let a = N::from(1000u32);
    let f = N::from(1_000_000_000_000_000u64);
    let target = N::from(10u64).pow(20);
    let r = stable_out([&b[0], &b[1]], &a, s, &f, &target, true);
    let q = xone_protocol_math::balancer_stable::quote_exact_out(
        [&b[0], &b[1]],
        &a,
        s,
        &f,
        &target,
        true,
    )
    .unwrap();
    assert_eq!(q.amount_in, r.input);
    let replay = xone_protocol_math::balancer_stable::quote_exact_in(
        [&b[0], &b[1]],
        &a,
        s,
        &f,
        &q.amount_in,
        true,
    )
    .unwrap();
    assert_eq!(
        &target - &replay.amount_out,
        N::from(5u32),
        "observed native StableMath GIVEN_OUT/GIVEN_IN difference"
    );
}

fn balancer_log_target(rng: &mut Rng, max: &N) -> N {
    let bits = max.bits() as usize;
    let exponent = (rng.next() as usize) % bits.max(1);
    let low = N::one() << exponent;
    let high = max.min(&((N::one() << (exponent + 1)) - 1u8)).clone();
    if high < low {
        max.clone()
    } else {
        let width = &high - &low + 1u8;
        low + N::from(rng.next()) % width
    }
}

#[test]
fn balancer_stable_arbitrary_exact_out_targets_compare_reference() {
    let mut rng = Rng(0x5a_b1e_2026_1229);
    let mut successful = [0usize; 2];
    let mut rejected = [0usize; 2];
    let mut errors = std::collections::BTreeMap::<String, usize>::new();
    for (direction, forward) in [true, false].into_iter().enumerate() {
        for _ in 0..40 {
            let d0 = 18;
            let d1 = 18;
            let b0 = N::from(1_000_000u64 + rng.next() % 99_000_000u64);
            let b1 = N::from(1_000_000u64 + rng.next() % 99_000_000u64);
            let s0 = scale(d0);
            let s1 = scale(d1);
            let a = amp(&mut rng);
            let f = fee(&mut rng);
            let b = [&b0, &b1];
            let s = [&s0, &s1];
            let max = b[usize::from(forward)] / 2u8;
            let targets = [
                balancer_log_target(&mut rng, &max),
                (&max / 8u8).max(N::one()),
                (&max / 4u8).max(N::one()),
                max.clone(),
                &max + 1u8,
            ];
            for target in targets {
                if target >= *b[usize::from(forward)] {
                    let actual = xone_protocol_math::balancer_stable::quote_exact_out(
                        b, &a, s, &f, &target, forward,
                    );
                    let error = actual.unwrap_err();
                    assert_eq!(error.0, "INSUFFICIENT_LIQUIDITY");
                    *errors.entry(error.0).or_default() += 1;
                    rejected[direction] += 1;
                    continue;
                }
                let expected = stable_out(b, &a, s, &f, &target, forward);
                let actual = xone_protocol_math::balancer_stable::quote_exact_out(
                    b, &a, s, &f, &target, forward,
                );
                match actual {
                    Ok(actual) => {
                        assert_eq!(actual.amount_in, expected.input);
                        assert_eq!(actual.next_balances, expected.next);
                        let replay_ref = stable_in(
                            b,
                            &a,
                            s,
                            &f,
                            &actual.amount_in,
                            forward,
                        );
                        let replay = xone_protocol_math::balancer_stable::quote_exact_in(
                            b,
                            &a,
                            s,
                            &f,
                            &actual.amount_in,
                            forward,
                        );
                        if replay_ref.out.is_zero() {
                            assert_eq!(replay.unwrap_err().0, "INSUFFICIENT_OUTPUT");
                        } else {
                            let replay = replay.unwrap();
                            assert_eq!(replay.amount_out, replay_ref.out);
                            assert_eq!(replay.next_balances, replay_ref.next);
                        }
                        successful[direction] += 1;
                    }
                    Err(error) => panic!(
                        "stable reference reached target but production rejected target={target}: {error:?}"
                    ),
                }
            }
        }
        eprintln!(
            "stable arbitrary zero_for_one={forward} successful={} rejected={} errors={errors:?}",
            successful[direction], rejected[direction]
        );
        assert!(successful[direction] >= 150);
    }
}

#[test]
fn balancer_weighted_arbitrary_exact_out_targets_compare_reference() {
    let mut rng = Rng(0x5a_b1e_2026_1230);
    let mut successful = [0usize; 2];
    let mut rejected = [0usize; 2];
    let mut errors = std::collections::BTreeMap::<String, usize>::new();
    for (direction, forward) in [true, false].into_iter().enumerate() {
        for _ in 0..40 {
            let d0 = 18;
            let d1 = 18;
            let b0 = N::from(1_000_000u64 + rng.next() % 99_000_000u64);
            let b1 = N::from(1_000_000u64 + rng.next() % 99_000_000u64);
            let s0 = scale(d0);
            let s1 = scale(d1);
            let f = fee(&mut rng);
            let w0 = one() / 100u32 * (1u32 + (rng.next() % 99) as u32);
            let w1 = one() - &w0;
            let b = [&b0, &b1];
            let s = [&s0, &s1];
            let w = [&w0, &w1];
            let balance_out = b[usize::from(forward)];
            let max = balance_out * 3u8 / 10u8;
            let targets = [
                balancer_log_target(&mut rng, &max),
                (&max / 8u8).max(N::one()),
                (&max / 4u8).max(N::one()),
                max.clone(),
                &max + 1u8,
            ];
            for target in targets {
                let expected_error = weighted_out_error(b, s, &target, forward);
                let expected = weighted_out(b, s, w, &f, &target, forward);
                let actual = xone_protocol_math::balancer_weighted::quote_exact_out_weighted(
                    b, s, w, &f, &target, forward,
                );
                match (expected_error, actual) {
                    (Some(code), Err(error)) => {
                        assert_eq!(error.0, code);
                        *errors.entry(error.0).or_default() += 1;
                        rejected[direction] += 1;
                    }
                    (Some(code), Ok(_)) => {
                        panic!("weighted reference rejected {code}, production accepted")
                    }
                    (None, Ok(actual)) => {
                        assert_eq!(actual.next_balances[usize::from(!forward)],
                            b[usize::from(!forward)] + &actual.amount_in);
                        assert_eq!(actual.next_balances[usize::from(forward)],
                            b[usize::from(forward)] - &target);
                        let input_bound = weighted_exact_out_bound(
                            &(b[usize::from(!forward)] * s[usize::from(!forward)] / one()),
                            s[usize::from(!forward)],
                            &f,
                            &expected.power,
                            &expected.exponent,
                        );
                        assert!(
                            if actual.amount_in >= expected.input {
                                &actual.amount_in - &expected.input
                            } else {
                                &expected.input - &actual.amount_in
                            } <= input_bound,
                            "weighted exact-out input rounding exceeds bound target={target} actual_input={} reference_input={} bound={} balances={b:?} scales={s:?} weights={w:?} fee={f} forward={forward}",
                            actual.amount_in,
                            expected.input,
                            input_bound
                        );
                        let replay_ref = weighted_in(b, s, w, &f, &actual.amount_in, forward);
                        let replay_error = weighted_in_error(
                            b,
                            s,
                            &f,
                            &actual.amount_in,
                            forward,
                            &replay_ref.out,
                        );
                        let replay = xone_protocol_math::balancer_weighted::quote_exact_in_weighted(
                            b, s, w, &f, &actual.amount_in, forward,
                        );
                        match (replay_error, replay) {
                            (None, Ok(replay)) => {
                                let replay_bound = weighted_exact_in_bound(
                                    &(b[usize::from(forward)] * s[usize::from(forward)] / one()),
                                    s[usize::from(forward)],
                                    &replay_ref.power,
                                    &replay_ref.exponent,
                                );
                                let output_delta = if replay.amount_out >= replay_ref.out {
                                    &replay.amount_out - &replay_ref.out
                                } else {
                                    &replay_ref.out - &replay.amount_out
                                };
                                assert!(output_delta <= replay_bound);
                                assert_eq!(
                                    replay.next_balances[usize::from(!forward)],
                                    b[usize::from(!forward)] + &actual.amount_in
                                );
                                assert_eq!(
                                    replay.next_balances[usize::from(forward)],
                                    b[usize::from(forward)] - &replay.amount_out
                                );
                            }
                            (Some(code), Err(error)) => assert_eq!(error.0, code),
                            (Some(code), Ok(_)) => panic!(
                                "weighted ExactIn reference rejected {code}, production accepted"
                            ),
                            (None, Err(error)) => panic!(
                                "weighted ExactIn reference accepted, production rejected {}",
                                error.0
                            ),
                        }
                        successful[direction] += 1;
                    }
                    (None, Err(error)) => panic!(
                        "weighted reference reached target but production rejected target={target}: {error:?}"
                    ),
                }
            }
        }
        eprintln!(
            "weighted arbitrary zero_for_one={forward} successful={} rejected={} errors={errors:?}",
            successful[direction], rejected[direction]
        );
        assert!(successful[direction] >= 150);
    }
}
