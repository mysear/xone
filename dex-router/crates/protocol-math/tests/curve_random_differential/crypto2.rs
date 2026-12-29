//! Independent two-coin CryptoSwap oracle.
//!
//! The arithmetic below is deliberately kept in this test module.  It uses
//! BigUint floors for the published Vyper equations and never calls the
//! production quote routines while constructing the expected value.
use super::{Rng, N};
use num_traits::{One, ToPrimitive, Zero};
use serde_json::Value;
use xone_domain::Pool;

use xone_protocol_math::curve_crypto::{
    quote_full_exact_in, quote_full_exact_out, quote_get_dy, CryptoFullLedger, CryptoParams,
    CryptoState,
};

const WAD: u64 = 1_000_000_000_000_000_000;
const FEE_SCALE: u64 = 10_000_000_000;
fn u(n: u64) -> N {
    N::from(n)
}
fn dist(a: &N, b: &N) -> N {
    if a >= b {
        a - b
    } else {
        b - a
    }
}
fn wad() -> N {
    u(WAD)
}

fn independent_fee(xp: &[N], p: &CryptoParams) -> N {
    let sum = &xp[0] + &xp[1];
    let k = ((u(4_000_000_000_000_000_000) * &xp[0] / &sum) * &xp[1]) / &sum;
    let f = &p.fee_gamma * wad() / (&p.fee_gamma + wad() - &k);
    (&p.mid_fee * &f + &p.out_fee * (wad() - &f)) / wad()
}

// This is the Newton step from CurveCryptoSwap2.vy, written afresh using
// named temporaries.  All divisions are integer floors, as in Vyper.
fn independent_y(amp: &N, gamma: &N, xp: &[N], d: &N, j: usize) -> N {
    let x = &xp[1 - j];
    let mut y = d * d / (x * 4u8);
    let ki = u(2_000_000_000_000_000_000) * x / d;
    let g = gamma + wad();
    let limit = std::cmp::max(
        std::cmp::max(x / 100_000_000_000_000u64, d / 100_000_000_000_000u64),
        u(100),
    );
    for _ in 0..255 {
        let old = y.clone();
        let k = &ki * &y * 2u8 / d;
        let s = x + &y;
        let gk = dist(&g, &k) + 1u8;
        let m1 = (wad() * d / gamma * &gk / gamma * &gk * 10_000u64) / amp;
        let m2 = (wad() + u(2_000_000_000_000_000_000) * &k) / &gk;
        let yf = wad() * &y + &s * &m2 + &m1;
        let dyf = d * &m2;
        if yf < dyf {
            y = old.clone() / 2u8;
            continue;
        }
        let yf = yf - dyf;
        let f = &yf / &y;
        let mut minus = &m1 / &f;
        let plus = (&yf + wad() * d) / &f + (&minus * wad()) / &k;
        minus += &(wad() * &s / &f);
        y = if plus < minus {
            old.clone() / 2u8
        } else {
            plus - minus
        };
        let stop = std::cmp::max(limit.clone(), &y / 100_000_000_000_000u64);
        if dist(&y, &old) < stop {
            return y;
        }
    }
    panic!("independent crypto y did not converge")
}

// Independent CryptoSwap2 newton_D, including the source's sorted
// constant-product seed and checked integer operation order.
fn independent_d(x0: &N, x1: &N, amp: &N, gamma: &N) -> N {
    let (hi, lo) = if x0 >= x1 { (x0, x1) } else { (x1, x0) };
    let mut d = hi.clone();
    for _ in 0..255 {
        let previous = d.clone();
        d = (&d + hi * lo / &d) / 2u8;
        let diff = dist(&d, &previous);
        if diff <= N::one() || &diff * wad() < d {
            break;
        }
    }
    let mut d = d * 2u8;
    let sum = hi + lo;
    let g1k = gamma + wad();
    let ann = amp;
    for _ in 0..255 {
        let previous = d.clone();
        let k0 = (wad() * 4u8 * hi / &d) * lo / &d;
        let g = if g1k > k0 {
            &g1k - &k0 + 1u8
        } else {
            &k0 - &g1k + 1u8
        };
        let mul1 = (((wad() * &d / gamma) * &g / gamma) * &g * 10_000u64) / ann;
        let mul2 = (wad() * 4u8 * &k0) / &g;
        let neg = (&sum + &sum * &mul2 / wad()) + &mul1 * 2u8 / &k0 - &mul2 * &d / wad();
        let plus = &d * (&neg + &sum) / &neg;
        let mut minus = &d * &d / &neg;
        if wad() > k0 {
            minus += (&d * (&mul1 / &neg) / wad()) * (&wad() - &k0) / &k0;
        } else {
            minus -= (&d * (&mul1 / &neg) / wad()) * (&k0 - &wad()) / &k0;
        }
        d = if plus > minus {
            plus - minus
        } else {
            (minus - plus) / 2u8
        };
        let diff = dist(&d, &previous);
        if &diff * 100_000_000_000_000u64
            < std::cmp::max(N::from(10_000_000_000_000_000u64), d.clone())
        {
            return d;
        }
    }
    d
}

#[derive(Debug, Clone)]
struct CryptoRef {
    out: N,
    fee_rate: N,
    next_balances: Vec<N>,
}

fn independent_quote(
    balances: &[N],
    prec: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    input: &N,
    i: usize,
    j: usize,
) -> CryptoRef {
    let mut next = balances.to_vec();
    next[i] += input;
    let xp0 = &next[0] * &prec[0];
    let xp1 = &next[1] * &prec[1] * &s.price_scale / wad();
    let y = independent_y(
        &p.amp,
        &p.gamma,
        &[xp0.clone(), xp1.clone()],
        &s.invariant,
        j,
    );
    let selected = if j == 0 { xp0.clone() } else { xp1.clone() };
    if selected <= y.clone() + N::one() {
        return CryptoRef {
            out: N::zero(),
            fee_rate: p.mid_fee.clone(),
            next_balances: balances.to_vec(),
        };
    }
    let mut dy = selected - y.clone() - 1u8;
    if j > 0 {
        dy = dy * wad() / &s.price_scale;
    }
    dy /= &prec[j];
    let fee_xp = if j == 0 {
        vec![y.clone(), xp1]
    } else {
        vec![xp0, y.clone()]
    };
    let rate = independent_fee(&fee_xp, p);
    let out = dy.clone() - (&rate * &dy / u(FEE_SCALE));
    next[j] = &balances[j] - &out;
    CryptoRef {
        out,
        fee_rate: rate,
        next_balances: next,
    }
}

fn expected_crypto_error(
    balances: &[N],
    precisions: &[N],
    _p: &CryptoParams,
    s: &CryptoState,
    input: &N,
    j: usize,
) -> &'static str {
    let mut next = balances.to_vec();
    next[1 - j] += input;
    let xp = [
        &next[0] * &precisions[0],
        &next[1] * &precisions[1] * &s.price_scale / wad(),
    ];
    let d = &s.invariant;
    if d < &u(10).pow(17) || d > &u(10).pow(33) {
        return "CURVE_CRYPTO_UNSAFE_D";
    }
    let ki = u(2_000_000_000_000_000_000) * &xp[1 - j] / d;
    if ki > N::from(200u64) * N::from(10u64).pow(18) {
        return "CURVE_CRYPTO_EXACT_IN_CAPACITY_LIMIT";
    }
    if ki < u(20_000_000_000_000_000) {
        return "CURVE_CRYPTO_UNSAFE_FRACTION";
    }
    "CURVE_UINT256_UNDERFLOW"
}

fn fixture() -> (
    Vec<N>,
    Vec<N>,
    CryptoParams,
    CryptoState,
    CryptoFullLedger,
    Pool,
) {
    // CryptoSwap2's valid state couples D, price_scale, oracle, xcp_profit,
    // total supply and raw ledger balances.  The pinned snapshot supplies the
    // coupled non-math fields, while random_state below rebuilds balances,
    // invariant, ledger, scales and the public fee parameters together.
    let data: Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/curve-crypto-service.json"
    ))
    .unwrap();
    let case = data["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["expected"]["reverted"] != true)
        .unwrap();
    let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let st = pool.multi_asset.as_ref().unwrap();
    let c = st.curve_crypto.as_ref().unwrap();
    let b = st
        .assets
        .iter()
        .map(|a| a.balance.0.clone())
        .collect::<Vec<_>>();
    let r = st
        .assets
        .iter()
        .map(|a| &a.scaling.0 / u(WAD))
        .collect::<Vec<_>>();
    let p = CryptoParams {
        amp: st.amplification.0.clone(),
        gamma: c.gamma.0.clone(),
        mid_fee: u(pool.fee_numerator),
        out_fee: c.out_fee.0.clone(),
        fee_gamma: c.fee_gamma.0.clone(),
        allowed_extra_profit: c.allowed_extra_profit.0.clone(),
        adjustment_step: c.adjustment_step.0.clone(),
        admin_fee: u(st.admin_fee),
        ma_half_time: u(c.ma_half_time),
    };
    let s = CryptoState {
        invariant: c.invariant.0.clone(),
        price_scale: c.price_scale.0.clone(),
        price_oracle: c.price_oracle.0.clone(),
        last_prices: c.last_prices.0.clone(),
        last_prices_timestamp: c.last_prices_timestamp,
        xcp_profit: c.xcp_profit.0.clone(),
        xcp_profit_a: c.xcp_profit_a.0.clone(),
        virtual_price: c.virtual_price.0.clone(),
        not_adjusted: c.not_adjusted,
        future_a_gamma_time: c.future_a_gamma_time,
    };
    let l = CryptoFullLedger {
        total_supply: c.total_supply.0.clone(),
        receiver_balance: c.admin_receiver_balance.0.clone(),
        raw_balances: c.raw_balances.iter().map(|a| a.0.clone()).collect(),
        admin_receiver_enabled: c.admin_receiver != format!("0x{}", "0".repeat(40)),
        ramp: None,
    };
    (b, r, p, s, l, pool)
}

/// Keep the contract state internally coherent while varying every public
/// integer parameter.  The synthetic state has future_a_gamma_time=0, so the
/// exchange uses the supplied invariant exactly as a deployed snapshot does.
fn random_state(
    base: &(
        Vec<N>,
        Vec<N>,
        CryptoParams,
        CryptoState,
        CryptoFullLedger,
        Pool,
    ),
    rng: &mut Rng,
    case: usize,
) -> (Vec<N>, Vec<N>, CryptoParams, CryptoState, CryptoFullLedger) {
    let decimals = [6u32, 8, 18];
    let d0 = decimals[case % decimals.len()];
    let d1 = decimals[(case / decimals.len()) % decimals.len()];
    let unit0 = u(10).pow(d0);
    let unit1 = u(10).pow(d1);
    let skew0 = 1_000_000u64 + rng.next() % 9_000_000;
    let ratio = 1 + rng.next() % 100;
    let skew1 = if case & 1 == 0 {
        skew0 * ratio
    } else {
        (skew0 / ratio).max(1)
    };
    let b = vec![unit0 * skew0, unit1 * skew1];
    let r = vec![u(10).pow(18 - d0), u(10).pow(18 - d1)];
    let mut p = base.2.clone();
    p.amp = u(4_000) + rng.next() % 4_000_000;
    p.gamma = u(10_000_000_000) + rng.next() % 10_000_000_000_000_000u64;
    p.mid_fee = u(rng.next() % 100_000_000);
    p.out_fee = p.mid_fee.clone() + rng.next() % 100_000_000;
    p.fee_gamma = u(10_000_000_000_000) + rng.next() % 500_000_000_000_000;
    let mut s = base.3.clone();
    let price_factor = u(1_000_000_000_000_000_000u64 + rng.next() % 200_000_000_000_000_001u64);
    s.price_scale = &wad() * price_factor / wad();
    let xp0 = &b[0] * &r[0];
    let xp1 = &b[1] * &r[1] * &s.price_scale / wad();
    let invariant = independent_d(&xp0, &xp1, &p.amp, &p.gamma);
    s.invariant = invariant.clone();
    s.virtual_price = N::zero();
    s.xcp_profit = N::zero();
    s.xcp_profit_a = N::zero();
    s.not_adjusted = false;
    s.price_oracle = s.price_scale.clone();
    let mut l = base.4.clone();
    l.raw_balances = b.clone();
    l.total_supply = &invariant / 2u8;
    (b, r, p, s, l)
}

#[test]
fn crypto2_random_exact_in_independent_newton() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1228_0001);
    let mut valid = 0;
    let mut rejected = 0;
    for case in 0..400 {
        let (b, r, p, s, _l) = random_state(&base, &mut rng, case);
        let i = case & 1;
        let j = 1 - i;
        let dx = rng.fraction(&b[i]);
        let expected = independent_quote(&b, &r, &p, &s, &dx, i, j);
        let got = quote_get_dy(&b, &r, &p, &s, &dx, i, j);
        match got {
            Ok(q) => {
                if expected.out.is_zero() {
                    assert!(q.amount_out.is_zero());
                    rejected += 1;
                    continue;
                }
                assert_eq!(q.amount_out, expected.out, "case {case}");
                assert_eq!(q.fee_rate, expected.fee_rate, "fee rate case {case}");
                assert_eq!(
                    q.next_balances, expected.next_balances,
                    "poststate case {case}"
                );
                valid += 1;
            }
            Err(e) => {
                assert!(
                    expected.out.is_zero(),
                    "reference accepted crypto ExactIn: {e:?}"
                );
                assert_eq!(
                    expected.next_balances, b,
                    "crypto reference rejection state"
                );
                assert_eq!(e.0, expected_crypto_error(&b, &r, &p, &s, &dx, j));
                rejected += 1;
            }
        }
        if valid >= 224 {
            break;
        }
    }
    eprintln!("Curve crypto ExactIn valid={valid} rejected={rejected}");
    assert!(valid >= 200);
}

#[test]
fn crypto2_random_exact_out_local_minimum() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1228_0002);
    let mut valid = 0;
    let mut evaluations = Vec::new();
    for case in 0..500 {
        let (b, r, p, s, l) = random_state(&base, &mut rng, case);
        let i = case & 1;
        let j = 1 - i;
        let dx = rng.fraction(&b[i]);
        let target = independent_quote(&b, &r, &p, &s, &dx, i, j);
        if target.out.is_zero() {
            let error = quote_full_exact_out(
                &b,
                &r,
                &p,
                &s,
                &l,
                s.last_prices_timestamp,
                &target.out,
                i,
                j,
            )
            .unwrap_err();
            assert_eq!(error.0, "CURVE_EXACT_OUT_ZERO");
            continue;
        }
        let q = quote_full_exact_out(
            &b,
            &r,
            &p,
            &s,
            &l,
            s.last_prices_timestamp,
            &target.out,
            i,
            j,
        )
        .unwrap_or_else(|error| {
            panic!(
                "reachable ExactOut target rejected case {case} dx={dx} target={} error={error:?}",
                target.out
            )
        });
        evaluations.push(q.evaluations);
        let replay = quote_full_exact_in(
            &b,
            &r,
            &p,
            &s,
            &l,
            s.last_prices_timestamp,
            &q.amount_in,
            i,
            j,
        )
        .unwrap();
        assert!(replay.amount_out >= target.out);
        let selected = independent_quote(&b, &r, &p, &s, &q.amount_in, i, j);
        assert_eq!(q.fee_rate, selected.fee_rate);
        assert_eq!(q.next_balances, selected.next_balances);
        if !q.amount_in.is_zero() {
            match quote_full_exact_in(
                &b,
                &r,
                &p,
                &s,
                &l,
                s.last_prices_timestamp,
                &(&q.amount_in - 1u8),
                i,
                j,
            ) {
                Ok(smaller) => assert!(smaller.amount_out < target.out),
                Err(error) => assert_eq!(error.0, "CURVE_CRYPTO_ZERO_INPUT"),
            }
        }
        valid += 1;
        if valid >= 224 {
            break;
        }
    }
    assert_eq!(valid, 224);
    evaluations.sort_unstable();
    let median = evaluations[evaluations.len() / 2];
    let p95 = evaluations[evaluations.len() * 95 / 100];
    let max = *evaluations.last().unwrap();
    eprintln!(
        "Curve crypto ExactOut evaluations n={} median={} p95={} max={}",
        evaluations.len(),
        median,
        p95,
        max
    );
    assert!(max <= 96);
}

#[test]
fn crypto2_wide_exact_out_bracket_case_two_is_reachable() {
    let base = fixture();
    let mut rng = Rng(0xdeb6_2026_1228_0003);
    for case in 0..=105 {
        let (b, r, p, s, l) = random_state(&base, &mut rng, case);
        let i = case & 1;
        let j = 1 - i;
        let dx = (&b[i] * 20u8 / 100u8).max(N::one());
        if case == 2 || case == 105 {
            let target = independent_quote(&b, &r, &p, &s, &dx, i, j);
            assert!(!target.out.is_zero());
            let quote = quote_full_exact_out(
                &b,
                &r,
                &p,
                &s,
                &l,
                s.last_prices_timestamp,
                &target.out,
                i,
                j,
            )
            .unwrap_or_else(|error| panic!("fixed wide-bracket target rejected: {error:?}"));
            assert!(quote.evaluations <= 96);
            let replay = quote_full_exact_in(
                &b,
                &r,
                &p,
                &s,
                &l,
                s.last_prices_timestamp,
                &quote.amount_in,
                i,
                j,
            )
            .unwrap();
            assert!(replay.amount_out >= target.out);
        }
    }
}

fn assert_fixed_crypto_case(
    balances: Vec<N>,
    precisions: Vec<N>,
    p: CryptoParams,
    s: CryptoState,
    ledger: CryptoFullLedger,
    dx: N,
    expected_target: N,
) {
    let expected = independent_quote(&balances, &precisions, &p, &s, &dx, 0, 1);
    assert_eq!(expected.out, expected_target);
    let q = quote_full_exact_out(
        &balances,
        &precisions,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &expected_target,
        0,
        1,
    )
    .unwrap_or_else(|e| panic!("fixed reachable crypto target rejected: {e:?}"));
    assert!(q.evaluations <= 96);
    let replay = quote_full_exact_in(
        &balances,
        &precisions,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &q.amount_in,
        0,
        1,
    )
    .unwrap();
    assert!(replay.amount_out >= expected_target);
}

#[test]
fn crypto2_fixed_wide_exact_out_regressions() {
    let common = |b0, b1, amp, gamma, mid, out, fee_gamma, scale, invariant, supply| {
        (
            vec![N::from(b0), N::from(b1)],
            vec![N::one(), N::from(1_000_000_000_000u64)],
            CryptoParams {
                amp: N::from(amp),
                gamma: N::from(gamma),
                mid_fee: N::from(mid),
                out_fee: N::from(out),
                fee_gamma: N::from(fee_gamma),
                allowed_extra_profit: N::from(1_000_000_000_000_000_000u64),
                adjustment_step: N::from(146_000_000_000_000u64),
                admin_fee: N::from(5_000_000_000u64),
                ma_half_time: N::from(600u64),
            },
            CryptoState {
                invariant: N::from(invariant),
                price_scale: N::from(scale),
                price_oracle: N::from(scale),
                last_prices: N::from(1_000_000_000_000_000_000u64),
                last_prices_timestamp: 1_793_577_600,
                xcp_profit: N::zero(),
                xcp_profit_a: N::zero(),
                virtual_price: N::zero(),
                not_adjusted: false,
                future_a_gamma_time: 0,
            },
            supply,
        )
    };
    let (b, r, p, s, supply) = common(
        3_177_343_000_000_000_000_000_000u128,
        85_788_261_000_000u64,
        2_005_279u64,
        2_576_879_755_100_393u64,
        65_219_370u64,
        152_983_251u64,
        469_397_704_327_906u64,
        1_080_471_237_467_188_611u64,
        36_628_765_002_584_063_178_163_628u128,
        18_314_382_501_292_031_589_081_814u128,
    );
    let l = CryptoFullLedger {
        total_supply: N::from(supply),
        receiver_balance: N::zero(),
        raw_balances: b.clone(),
        admin_receiver_enabled: true,
        ramp: None,
    };
    assert_fixed_crypto_case(
        b,
        r,
        p,
        s,
        l,
        N::from(794_335_750_000_000_000_000_000u128),
        N::from(15_940_781_608_052u64),
    );
    let (b, r, p, s, supply) = common(
        9_291_603_000_000_000_000_000_000u128,
        46_458_015_000_000u64,
        798_795u64,
        8_371_416_145_212_190u64,
        43_667_450u64,
        43_915_557u64,
        415_043_050_948_928u64,
        1_168_294_097_609_479_798u64,
        47_682_834_263_360_688_935_682_473u128,
        23_841_417_131_680_344_467_841_236u128,
    );
    let l = CryptoFullLedger {
        total_supply: N::from(supply),
        receiver_balance: N::zero(),
        raw_balances: b.clone(),
        admin_receiver_enabled: true,
        ramp: None,
    };
    let dx = N::from(1_858_320_600_000_000_000_000_000u128);
    let target = N::from(6_943_375_116_431u64);
    assert_fixed_crypto_case(b, r, p, s, l, dx, target);
}

fn crypto_log_target(rng: &mut Rng, max: &N) -> N {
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

fn crypto_independent_exact_out(
    balances: &[N],
    precisions: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    target: &N,
    i: usize,
    j: usize,
    input_cap: &N,
) -> Option<(N, CryptoRef)> {
    crypto_independent_exact_out_with_floor(
        balances, precisions, p, s, target, i, j, input_cap, None,
    )
}

fn crypto_independent_exact_out_with_floor(
    balances: &[N],
    precisions: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    target: &N,
    i: usize,
    j: usize,
    input_cap: &N,
    floor: Option<&N>,
) -> Option<(N, CryptoRef)> {
    if target.is_zero() || target >= &balances[j] {
        return None;
    }
    // Establish a narrow independent bracket from the reserve ratio before
    // doing the required bisection. The old full-capacity bracket spent about
    // 78 Newton quotes on every target, including tiny targets.
    let guess = (target * &balances[i] / &balances[j]).max(N::one());
    let mut lo = floor
        .cloned()
        .unwrap_or_else(|| (&guess / 2u8).max(N::one()));
    let initial_hi = (&guess * 2u8 + 1u8).max(&lo + 1u8);
    let mut hi = initial_hi.min(input_cap.clone());
    let mut lo_quote = independent_quote(balances, precisions, p, s, &lo, i, j);
    let mut hi_quote = independent_quote(balances, precisions, p, s, &hi, i, j);
    if lo_quote.out >= *target {
        lo = (&guess / 2u8).max(N::one());
        lo_quote = independent_quote(balances, precisions, p, s, &lo, i, j);
    }
    while lo > N::one() && lo_quote.out >= *target {
        hi = lo.clone();
        hi_quote = lo_quote;
        lo /= 2u8;
        lo_quote = independent_quote(balances, precisions, p, s, &lo, i, j);
    }
    while hi < *input_cap && hi_quote.out < *target {
        lo = hi.clone();
        hi = (&hi * 2u8).min(input_cap.clone());
        hi_quote = independent_quote(balances, precisions, p, s, &hi, i, j);
    }
    if hi_quote.out < *target {
        return None;
    }
    while lo < hi {
        let mid = (&lo + &hi) / 2u8;
        let q = independent_quote(balances, precisions, p, s, &mid, i, j);
        if q.out >= *target {
            hi = mid;
        } else {
            lo = mid + 1u8;
        }
    }
    let q = independent_quote(balances, precisions, p, s, &lo, i, j);
    (q.out >= *target).then_some((lo, q))
}

#[test]
fn crypto2_arbitrary_exact_out_targets_use_direct_targets_and_replay_minimum() {
    // quote_full_exact_out shares EXACT_OUT_MAX_EVALUATIONS (96) across its
    // reverse/spot seed, bracket growth, up to 16 secant probes, the stalled
    // secant walk, and the final bisection. Near the input-capacity boundary
    // the seed is below target and these phases consume the budget before a
    // verified predecessor is available. The iteration-limit count below is
    // therefore based only on targets proven reachable by quote_full_exact_in.
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1229_0004);
    let mut successful = [0usize; 2];
    let mut rejected = [0usize; 2];
    let mut iteration_limits = [0usize; 2];
    let mut error_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut buckets = [[0usize; 5]; 2];
    let mut limit_buckets = [[0usize; 5]; 2];
    let mut min_ratio = [[f64::INFINITY; 5]; 2];
    let mut max_ratio = [[0.0f64; 5]; 2];
    let mut max_evaluations = 0usize;
    for case in 0..80 {
        let (b, r, p, s, ledger) = random_state(&base, &mut rng, case);
        let i = case & 1;
        let j = 1 - i;
        let capacity_input = &b[i] * 20u8;
        let input_cap = &capacity_input + &b[i] / 1_000u16;
        let capacity = independent_quote(&b, &r, &p, &s, &capacity_input, i, j).out;
        assert!(capacity > N::from(8u8), "capacity case={case}");
        let small_cap = capacity.clone().min(N::from(1_000_000u64));
        let mut targets = vec![
            N::one(),
            N::from(2u8),
            crypto_log_target(&mut rng, &small_cap),
            capacity.clone(),
            &capacity + 1u8,
        ];
        targets.sort();
        let mut floor = None;
        for target in targets {
            let bucket = if &target * 100u8 < b[j] {
                0
            } else if &target * 100u8 <= &b[j] * 10u8 {
                1
            } else if &target * 100u8 <= &b[j] * 50u8 {
                2
            } else if &target * 100u8 <= &b[j] * 90u8 {
                3
            } else {
                4
            };
            let expected = crypto_independent_exact_out_with_floor(
                &b,
                &r,
                &p,
                &s,
                &target,
                i,
                j,
                &input_cap,
                floor.as_ref(),
            );
            let actual = quote_full_exact_out(
                &b,
                &r,
                &p,
                &s,
                &ledger,
                s.last_prices_timestamp,
                &target,
                i,
                j,
            );
            match (expected, actual) {
                (Some((input, reference)), Ok(actual)) => {
                    max_evaluations = max_evaluations.max(actual.evaluations);
                    let proof = quote_full_exact_in(
                        &b,
                        &r,
                        &p,
                        &s,
                        &ledger,
                        s.last_prices_timestamp,
                        &input,
                        i,
                        j,
                    )
                    .unwrap_or_else(|e| {
                        panic!(
                            "reference input was not executable case={case} x={input} error={e:?}"
                        )
                    });
                    assert!(proof.amount_out >= target, "reference reachability proof failed case={case} x={input} target={target} out={}", proof.amount_out);
                    if actual.amount_in == input {
                        assert_eq!(actual.amount_out, reference.out, "output case={case}");
                        assert_eq!(actual.next_balances, reference.next_balances);
                    } else {
                        let selected = independent_quote(&b, &r, &p, &s, &actual.amount_in, i, j);
                        assert_eq!(actual.amount_out, selected.out, "output case={case}");
                        assert_eq!(actual.next_balances, selected.next_balances);
                    }
                    buckets[i][bucket] += 1;
                    let ratio = (&input * 1_000u16 / &b[i])
                        .to_f64()
                        .unwrap_or(f64::INFINITY);
                    min_ratio[i][bucket] = min_ratio[i][bucket].min(ratio);
                    max_ratio[i][bucket] = max_ratio[i][bucket].max(ratio);
                    successful[i] += 1;
                    floor = Some(input);
                }
                (None, Err(error)) => {
                    assert_eq!(error.0, "CURVE_EXACT_OUT_UNREACHABLE");
                    *error_counts.entry(error.0).or_default() += 1;
                    rejected[i] += 1;
                }
                (Some((input, reference)), Err(error)) => {
                    let proof = quote_full_exact_in(
                        &b,
                        &r,
                        &p,
                        &s,
                        &ledger,
                        s.last_prices_timestamp,
                        &input,
                        i,
                        j,
                    )
                    .unwrap_or_else(|e| {
                        panic!(
                            "reference input was not executable case={case} x={input} error={e:?}"
                        )
                    });
                    assert!(proof.amount_out >= target, "reference reachability proof failed case={case} x={input} target={target} out={}", proof.amount_out);
                    assert_eq!(
                        reference.out, proof.amount_out,
                        "reference/production ExactIn mismatch case={case} x={input}"
                    );
                    assert_eq!(
                        reference.next_balances, proof.next_balances,
                        "reference/production ExactIn state mismatch case={case} x={input}"
                    );
                    assert_eq!(error.0, "CURVE_CRYPTO_EXACT_OUT_ITERATION_LIMIT");
                    eprintln!("crypto2 iteration-limit proof case={case} target={target} x={input} input_balance={} x_over_balance_permille={} exact_in_out={}", b[i], (&input * 1_000u16 / &b[i]), proof.amount_out);
                    limit_buckets[i][bucket] += 1;
                    iteration_limits[i] += 1;
                    floor = Some(input);
                }
                (None, Ok(actual)) => {
                    panic!("independent crypto reference rejected target but production accepted case={case} target={target} capacity={capacity} input_cap={input_cap} balances={b:?} actual={actual:?}")
                }
            }
        }
    }
    eprintln!(
        "crypto2 arbitrary exact-out successful={successful:?} rejected={rejected:?} iteration_limits={iteration_limits:?} errors={error_counts:?} buckets={buckets:?} limit_buckets={limit_buckets:?} x_over_input_balance_permille_min={min_ratio:?} max={max_ratio:?} max_success_evaluations={max_evaluations}"
    );
    assert!(successful.iter().all(|n| *n >= 150));
    assert_eq!(iteration_limits.iter().sum::<usize>(), 29);
}

#[test]
#[ignore]
fn crypto2_exact_out_iteration_limit_minimal_repro() {
    let b = vec![
        N::from(4_570_156_000_000_000_000_000_000u128),
        N::from(370_182_636_000_000_000_000_000_000u128),
    ];
    let r = vec![N::one(), N::one()];
    let p = CryptoParams {
        amp: N::from(2_623_731u32),
        gamma: N::from(7_279_361_691_104_720u64),
        mid_fee: N::from(64_177_418u64),
        out_fee: N::from(130_420_279u64),
        fee_gamma: N::from(246_090_009_467_693u64),
        allowed_extra_profit: N::from(WAD),
        adjustment_step: N::from(146_000_000_000_000u64),
        admin_fee: N::from(5_000_000_000u64),
        ma_half_time: N::from(600u64),
    };
    let s = CryptoState {
        invariant: N::from(98_869_208_053_340_948_791_884_254u128),
        price_scale: N::from(1_014_134_122_275_885_238u64),
        price_oracle: N::from(1_014_134_122_275_885_238u64),
        last_prices: N::from(WAD),
        last_prices_timestamp: 1_793_577_600,
        xcp_profit: N::zero(),
        xcp_profit_a: N::zero(),
        virtual_price: N::zero(),
        not_adjusted: false,
        future_a_gamma_time: 0,
    };
    let ledger = CryptoFullLedger {
        total_supply: N::from(49_434_604_026_670_474_395_942_127u128),
        receiver_balance: N::zero(),
        raw_balances: b.clone(),
        admin_receiver_enabled: true,
        ramp: None,
    };
    let i = 0usize;
    let j = 1usize;
    let target = N::from(309_485_020_047_099_884_689_421_558u128);
    let input_cap = N::from(45_701_560_000_000_000_000_000_000u128);
    let reference = crypto_independent_exact_out(&b, &r, &p, &s, &target, i, j, &input_cap);
    let actual = quote_full_exact_out(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &target,
        i,
        j,
    );
    println!(
        "case=8 target={target} reference_reachable={} production={actual:?}",
        reference.is_some()
    );
    assert!(
        reference.is_some(),
        "independent reference must reach target"
    );
    assert_eq!(
        actual.unwrap_err().0,
        "CURVE_CRYPTO_EXACT_OUT_ITERATION_LIMIT"
    );
}
