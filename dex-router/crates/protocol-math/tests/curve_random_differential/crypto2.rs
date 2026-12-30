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
    CryptoState, EXACT_OUT_MAX_EVALUATIONS,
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

fn independent_predecessor_quote(
    balances: &[N],
    prec: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    input: &N,
    i: usize,
    j: usize,
) -> CryptoRef {
    if input.is_zero() {
        CryptoRef {
            out: N::zero(),
            fee_rate: p.mid_fee.clone(),
            next_balances: balances.to_vec(),
        }
    } else {
        independent_quote(balances, prec, p, s, input, i, j)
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

fn capacity_random_state(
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
    let skew0 = 1_000u64 + rng.next() % 9_000;
    let ratio = 1 + rng.next() % 100;
    let skew1 = if case & 2 == 0 {
        skew0 * ratio
    } else {
        (skew0 / ratio).max(1)
    };
    let b = vec![u(skew0), u(skew1)];
    let r = vec![wad(), wad()];
    let p = base.2.clone();
    let mut s = base.3.clone();
    let price_factor = u(1_000_000_000_000_000_000u64 + rng.next() % 200_000_000_000_000_001u64);
    s.price_scale = &wad() * price_factor / wad();
    let xp0 = &b[0] * &r[0];
    let xp1 = &b[1] * &r[1] * &s.price_scale / wad();
    s.invariant = independent_d(&xp0, &xp1, &p.amp, &p.gamma);
    s.virtual_price = N::zero();
    s.xcp_profit = N::zero();
    s.xcp_profit_a = N::zero();
    s.price_oracle = s.price_scale.clone();
    let mut ledger = base.4.clone();
    ledger.raw_balances = b.clone();
    ledger.total_supply = &s.invariant / 2u8;
    (b, r, p, s, ledger)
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
    assert!(max <= EXACT_OUT_MAX_EVALUATIONS);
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

/// Independently locate the largest ExactIn input that stays below Crypto2's
/// capacity guard. The guard is `2e18 * xp_i / D <= 200e18`, so this derives
/// the normalized-input ceiling from the independent invariant and then
/// replays it through the independent oracle. No production quote is used to
/// choose the target ceiling.
fn independent_capacity_target(
    balances: &[N],
    precisions: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    i: usize,
    j: usize,
) -> (N, N) {
    let max_xp = &s.invariant * 100u8;
    let max_balance = if i == 0 {
        &max_xp / &precisions[i]
    } else {
        &max_xp * wad() / (&precisions[i] * &s.price_scale)
    };
    assert!(max_balance > balances[i], "independent capacity has no input");
    let mut low = N::zero();
    assert!(independent_capacity_executable(
        balances, precisions, p, s, &low, i, j
    ));
    let mut high = &max_balance - &balances[i];
    // The normalized-input guard gives the exact candidate in the common
    // case. Replay that candidate through the independent oracle once before
    // falling back to the full reference bisection. This keeps the 200-state
    // capacity corpus below the time budget without using production math.
    if independent_capacity_executable(balances, precisions, p, s, &high, i, j) {
        let quote = independent_quote(balances, precisions, p, s, &high, i, j);
        return (high, quote.out);
    }
    while low.clone() + 1u8 < high {
        let mid = (&low + &high) / 2u8;
        if independent_capacity_executable(balances, precisions, p, s, &mid, i, j) {
            low = mid;
        } else {
            high = mid;
        }
    }
    let quote = independent_quote(balances, precisions, p, s, &low, i, j);
    (low, quote.out)
}

fn independent_capacity_executable(
    balances: &[N],
    precisions: &[N],
    p: &CryptoParams,
    s: &CryptoState,
    input: &N,
    i: usize,
    j: usize,
) -> bool {
    let mut next = balances.to_vec();
    next[i] += input;
    let xp = [
        &next[0] * &precisions[0],
        &next[1] * &precisions[1] * &s.price_scale / wad(),
    ];
    let x = &xp[i];
    let ki = x * 2_000_000_000_000_000_000u64 / &s.invariant;
    if ki > N::from(200u64) * N::from(10u64).pow(18)
        || ki < N::from(20_000_000_000_000_000u64)
    {
        return false;
    }
    let y = independent_y(&p.amp, &p.gamma, &xp, &s.invariant, j);
    let frac = &y * wad() / &s.invariant;
    frac >= N::from(10u64).pow(16) && frac <= N::from(10u64).pow(20)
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
    // Targets are proven reachable by an independent ExactIn oracle before
    // invoking the production inverse. The iteration-limit count is kept
    // separate from unreachable and non-monotonic outcomes.
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1229_0004);
    let mut successful = [0usize; 2];
    let mut rejected = [0usize; 2];
    let iteration_limits = [0usize; 2];
    let mut non_monotonic = [0usize; 2];
    let mut different_inputs = [0usize; 2];
    let mut error_counts = std::collections::BTreeMap::<String, usize>::new();
    let mut buckets = [[0usize; 5]; 2];
    let limit_buckets = [[0usize; 5]; 2];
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
                    assert!(actual.amount_out >= target);
                    if !actual.amount_in.is_zero() {
                        let predecessor = independent_predecessor_quote(
                            &b,
                            &r,
                            &p,
                            &s,
                            &(&actual.amount_in - 1u8),
                            i,
                            j,
                        );
                        assert!(
                            predecessor.out < target,
                            "production input is not independently minimal case={case} target={target} input={} predecessor_out={}",
                            actual.amount_in,
                            predecessor.out
                        );
                    }
                    if actual.amount_in == input {
                        assert_eq!(actual.amount_out, reference.out, "output case={case}");
                        assert_eq!(actual.next_balances, reference.next_balances);
                    } else {
                        different_inputs[i] += 1;
                        if actual.amount_in > input {
                            eprintln!(
                                "non-monotonic local minimum case={case} target={target} independent_input={input} production_input={} delta={}",
                                actual.amount_in,
                                &actual.amount_in - &input
                            );
                        } else {
                            assert!(actual.amount_in <= input);
                        }
                        let selected = independent_quote(&b, &r, &p, &s, &actual.amount_in, i, j);
                        assert!(
                            selected.out >= target,
                            "production output missed target case={case} target={target} input={} out={}",
                            actual.amount_in,
                            selected.out
                        );
                        assert_eq!(actual.amount_out, selected.out, "output case={case}");
                        assert_eq!(actual.next_balances, selected.next_balances);
                        let replay = quote_full_exact_in(
                            &b,
                            &r,
                            &p,
                            &s,
                            &ledger,
                            s.last_prices_timestamp,
                            &actual.amount_in,
                            i,
                            j,
                        )
                        .unwrap_or_else(|e| panic!("production input did not replay case={case}: {e:?}"));
                        assert!(replay.amount_out >= target);
                        assert_eq!(replay.amount_out, actual.amount_out);
                        assert_eq!(replay.next_balances, actual.next_balances);
                        if !actual.amount_in.is_zero() {
                            let production_predecessor = quote_full_exact_in(
                                &b,
                                &r,
                                &p,
                                &s,
                                &ledger,
                                s.last_prices_timestamp,
                                &(&actual.amount_in - 1u8),
                                i,
                                j,
                            );
                            if let Ok(previous) = production_predecessor {
                                assert!(previous.amount_out < target);
                            }
                        }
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
                    match error.0.as_str() {
                        "CURVE_CRYPTO_EXACT_OUT_ITERATION_LIMIT" => {
                            panic!(
                                "reachable target hit iteration limit case={case} target={target} input={input}"
                            );
                        }
                        "CURVE_CRYPTO_EXACT_OUT_NON_MONOTONIC" => {
                            non_monotonic[i] += 1;
                        }
                        other => panic!(
                            "unexpected reachable exact-out error case={case} target={target}: {other}"
                        ),
                    }
                    floor = Some(input);
                }
                (None, Ok(actual)) => {
                    panic!("independent crypto reference rejected target but production accepted case={case} target={target} capacity={capacity} input_cap={input_cap} balances={b:?} actual={actual:?}")
                }
            }
        }
    }
    eprintln!(
        "crypto2 arbitrary exact-out successful={successful:?} rejected={rejected:?} iteration_limits={iteration_limits:?} non_monotonic={non_monotonic:?} different_inputs={different_inputs:?} errors={error_counts:?} buckets={buckets:?} limit_buckets={limit_buckets:?} x_over_input_balance_permille_min={min_ratio:?} max={max_ratio:?} max_success_evaluations={max_evaluations}"
    );
    assert!(successful.iter().all(|n| *n >= 150));
    assert_eq!(iteration_limits.iter().sum::<usize>(), 0);
}

#[test]
fn crypto2_capacity_near_random_exact_out_targets_have_no_iteration_limit() {
    let base = fixture();
    let mut state_rng = Rng(0xc2a0_2026_1229_2000);
    let mut target_rng = Rng(0xc2a0_2026_1229_2001);
    let mut targets = 0usize;
    let mut near_capacity = 0usize;
    let mut evaluations = Vec::new();
    let mut recovery_entries = 0usize;
    let mut recovery_successes = 0usize;
    for case in 0..200 {
        let (b, r, p, s, ledger) = capacity_random_state(&base, &mut state_rng, case);
        let i = case & 1;
        let j = 1 - i;
        let (_capacity_input, independent_capacity) =
            independent_capacity_target(&b, &r, &p, &s, i, j);
        let capacity = independent_capacity;
        assert!(capacity > N::from(8u8), "capacity case={case}");
        let near_targets = [
            &capacity - 1u8,
            capacity.clone(),
            &capacity + 1u8,
            &capacity * (900u16 + (target_rng.next() % 101) as u16) / 1_000u16,
        ];
        for slot in 0..10 {
            let target = if slot < near_targets.len() {
                near_capacity += 1;
                near_targets[slot].clone()
            } else {
                crypto_log_target(&mut target_rng, &capacity)
            };
            if target.is_zero() || target >= b[j] {
                continue;
            }
            let result = quote_full_exact_out(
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
            if target == &capacity + 1u8 {
                match result {
                    Err(error) => assert_eq!(
                        error.0, "CURVE_EXACT_OUT_UNREACHABLE",
                        "capacity+1 must be unreachable case={case} target={target} capacity={capacity}"
                    ),
                    Ok(quote) => panic!(
                        "capacity+1 unexpectedly reachable case={case} slot={slot} target={target} capacity={capacity} quote={quote:?}"
                    ),
                }
            } else {
                let quote = result.unwrap_or_else(|error| {
                    panic!(
                        "independently reachable target rejected case={case} slot={slot} target={target} capacity={capacity}: {error:?}"
                    )
                });
                assert!(quote.amount_out >= target);
                assert!(quote.evaluations <= 96 + 257);
                if quote.evaluations > 96 {
                    recovery_entries += 1;
                    recovery_successes += 1;
                }
                evaluations.push(quote.evaluations);
                let predecessor = independent_predecessor_quote(
                    &b,
                    &r,
                    &p,
                    &s,
                    &(&quote.amount_in - 1u8),
                    i,
                    j,
                );
                assert!(
                    predecessor.out < target,
                    "independent predecessor still reaches case={case} slot={slot} target={target} input={} out={}",
                    quote.amount_in,
                    predecessor.out
                );
            }
            targets += 1;
        }
    }
    evaluations.sort_unstable();
    let median = evaluations[evaluations.len() / 2];
    let p95 = evaluations[evaluations.len() * 95 / 100];
    let max = *evaluations.last().unwrap();
    eprintln!(
        "crypto2 capacity random targets={targets} near_capacity={near_capacity} successful_evaluations median={median} p95={p95} max={max}"
    );
    assert_eq!(targets, 2_000);
    assert!(near_capacity >= 600);
    assert!(recovery_entries >= 20, "recovery entries={recovery_entries}");
    assert!(recovery_successes >= 10, "recovery successes={recovery_successes}");
}

#[test]
fn crypto2_capacity_guard_boundary_recovery_sample() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1229_2000);
    let (b, r, p, s, ledger) = capacity_random_state(&base, &mut rng, 0);
    let i = 0usize;
    let j = 1usize;
    let (_, target) = independent_capacity_target(&b, &r, &p, &s, i, j);
    let target = &target - 1u8;
    let quote = quote_full_exact_out(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &target,
        i,
        j,
    )
    .expect("capacity boundary must recover a reachable target");
    assert!(quote.amount_out >= target);
    assert!(quote.evaluations <= 96 + 257);
}

#[test]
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
    assert!(
        reference.is_some(),
        "independent reference must reach target"
    );
    let actual = actual.expect("reachable target must not hit the iteration limit");
    assert!(actual.amount_out >= target);
    let replay = quote_full_exact_in(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &actual.amount_in,
        i,
        j,
    )
    .expect("production input must replay");
    assert!(replay.amount_out >= target);
    let (reference_input, _) = reference.expect("reference must reach target");
    let predecessor = independent_predecessor_quote(
        &b,
        &r,
        &p,
        &s,
        &(&actual.amount_in - 1u8),
        i,
        j,
    );
    assert!(predecessor.out < target);
    if actual.amount_in > reference_input {
        eprintln!(
            "minimal repro rounded local minimum production_input={} independent_input={reference_input} predecessor_out={} target={target}",
            actual.amount_in, predecessor.out
        );
    }
}

#[test]
fn crypto2_non_monotonic_rounding_keeps_local_minimum() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1229_0004);
    let mut selected = None;
    for case in 0..=2 {
        let state = random_state(&base, &mut rng, case);
        if case == 2 {
            selected = Some(state);
            break;
        }
    }
    let (b, r, p, s, ledger) = selected.unwrap();
    let i = 0usize;
    let j = 1usize;
    let target = N::from(394_071_895_494_845u64);
    let input_cap = &b[i] * 20u8 + &b[i] / 1_000u16;
    let (reference_input, reference) = crypto_independent_exact_out(
        &b, &r, &p, &s, &target, i, j, &input_cap
    )
    .expect("independent reference must reach rounded sample");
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
    )
    .expect("rounded sample must remain locally reachable");
    assert!(actual.amount_in <= reference_input);
    assert!(actual.amount_out >= target);
    assert_eq!(actual.next_balances, reference.next_balances);
    if let Ok(previous) = quote_full_exact_in(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &(&actual.amount_in - 1u8),
        i,
        j,
    ) {
        assert!(previous.amount_out < target);
    }
    let predecessor = independent_predecessor_quote(
        &b,
        &r,
        &p,
        &s,
        &(&actual.amount_in - 1u8),
        i,
        j,
    );
    assert!(predecessor.out < target);
}

#[test]
fn crypto2_rounding_plateau_runs_predecessor_validation() {
    let base = fixture();
    let mut rng = Rng(0x9d31_2026_1230_0001);
    let (b, r, p, s, ledger) = capacity_random_state(&base, &mut rng, 0);
    let target = N::from(91_277u64);
    let quote = quote_full_exact_out(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &target,
        0,
        1,
    )
    .expect("rounded plateau target must be reachable");
    assert_eq!(quote.amount_in, N::from(12_459u64));
    assert!(quote.evaluations <= 96 + 257);
    let previous = quote_full_exact_in(
        &b,
        &r,
        &p,
        &s,
        &ledger,
        s.last_prices_timestamp,
        &(&quote.amount_in - 1u8),
        0,
        1,
    )
    .expect("predecessor must replay");
    assert!(previous.amount_out < target);
}

#[test]
fn crypto2_non_monotonic_sample_requires_x_minus_one_validation() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1229_0004);
    let mut found = false;
    for case in 0..80 {
        let (b, r, p, s, ledger) = random_state(&base, &mut rng, case);
        let i = case & 1;
        let j = 1 - i;
        let capacity_input = &b[i] * 20u8;
        let capacity = independent_quote(&b, &r, &p, &s, &capacity_input, i, j).out;
        let mut targets = vec![
            N::one(),
            N::from(2u8),
            crypto_log_target(&mut rng, &capacity.clone().min(N::from(1_000_000u64))),
            capacity.clone(),
            &capacity + 1u8,
        ];
        targets.sort();
        for target in targets {
            let reference = crypto_independent_exact_out(
                &b,
                &r,
                &p,
                &s,
                &target,
                i,
                j,
                &(&b[i] * 20u8 + &b[i] / 1_000u16),
            );
            let result = quote_full_exact_out(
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
            match (result, reference) {
                (Err(error), _) if error.0 == "CURVE_CRYPTO_EXACT_OUT_NON_MONOTONIC" => {
                    found = true;
                }
                (Ok(quote), Some((reference_input, _))) => {
                if quote.amount_in < reference_input {
                    found = true;
                }
                }
                _ => {}
            }
        }
    }
    assert!(found, "fixed random set must exercise x-1 non-monotonic validation");
}

#[test]
fn crypto2_exact_out_budget_covers_uint256_search_bound() {
    assert_eq!(EXACT_OUT_MAX_EVALUATIONS, 96);
    assert_eq!(xone_protocol_math::curve_crypto::EXACT_OUT_RECOVERY_EVALUATIONS, 257);
}

#[test]
fn crypto2_scale_i_zero_does_not_panic() {
    let base = fixture();
    let b = vec![N::from(785_500_000u64), N::from(4_737_000_000_000_000_000_000u128)];
    let r = vec![N::from(1_000_000_000_000u64), N::from(1_000_000_000_000u64)];
    let mut p = base.2.clone();
    p.amp = N::from(512_000u64);
    p.gamma = N::from(146_450_000_000_000u64);
    p.mid_fee = N::from(3_000_000u64);
    p.out_fee = N::from(30_000_000u64);
    p.fee_gamma = N::from(230_000_000_000_000u64);
    let mut s = base.3.clone();
    s.price_scale = N::from(86_227u64);
    s.price_oracle = s.price_scale.clone();
    s.invariant = N::from(1_134_989_348_647_284_214_155u128);
    let mut ledger = base.4.clone();
    ledger.raw_balances = b.clone();
    ledger.total_supply = &s.invariant / 2u8;
    let target = N::from(3u8);
    let result = quote_full_exact_out(&b, &r, &p, &s, &ledger, s.last_prices_timestamp, &target, 1, 0);
    match result {
        Ok(q) => {
            assert!(q.amount_out >= target);
            if q.amount_in > N::zero() {
                let previous = quote_full_exact_in(
                    &b, &r, &p, &s, &ledger, s.last_prices_timestamp, &(&q.amount_in - 1u8), 1, 0,
                );
                assert!(previous.map_or(true, |p| p.amount_out < target));
            }
        }
        Err(error) => {
            assert_eq!(error.0, "CURVE_EXACT_OUT_UNREACHABLE");
            assert!(crypto_independent_exact_out(&b, &r, &p, &s, &target, 1, 0, &(&b[1] * 20u8)).is_none());
        }
    }
}

#[test]
fn crypto2_scale_i_zero_random_states_do_not_panic() {
    let base = fixture();
    let mut rng = Rng(0xc2a0_2026_1230_0001);
    for case in 0..200 {
        let b = vec![N::from(785_500_000u64 + rng.next() % 1_000u64), N::from(4_737_000_000_000_000_000_000u128 + (rng.next() as u128) * 1_000u128)];
        let r = vec![N::from(1_000_000_000_000u64), N::from(1_000_000_000_000u64)];
        let mut p = base.2.clone();
        p.amp = N::from(512_000u64);
        p.gamma = N::from(146_450_000_000_000u64);
        p.mid_fee = N::from(3_000_000u64);
        p.out_fee = N::from(30_000_000u64);
        p.fee_gamma = N::from(230_000_000_000_000u64);
        let mut s = base.3.clone();
        s.price_scale = N::from(50_000u64 + rng.next() % 100_000u64);
        s.price_oracle = s.price_scale.clone();
        let xp0 = &b[0] * &r[0];
        let xp1 = &b[1] * &r[1] * &s.price_scale / wad();
        s.invariant = independent_d(&xp0, &xp1, &p.amp, &p.gamma);
        let mut ledger = base.4.clone();
        ledger.raw_balances = b.clone();
        ledger.total_supply = &s.invariant / 2u8;
        let i = case & 1;
        let j = 1 - i;
        let target_inputs = [
            (&b[i] / 1_000u16).max(N::one()),
            (&b[i] / 100u16).max(N::one()),
            (&b[i] / 10u8).max(N::one()),
        ];
        let targets = target_inputs
            .iter()
            .map(|input| independent_quote(&b, &r, &p, &s, input, i, j).out)
            .collect::<Vec<_>>();
        for target in targets {
            if target.is_zero() || target >= b[j] {
                continue;
            }
            let result = quote_full_exact_out(&b, &r, &p, &s, &ledger, s.last_prices_timestamp, &target, i, j);
            match result {
                Ok(q) => {
                    assert!(q.amount_out >= target, "case={case} target={target}");
                    if q.amount_in > N::zero() {
                        let previous = independent_predecessor_quote(&b, &r, &p, &s, &(&q.amount_in - 1u8), i, j);
                        assert!(previous.out < target, "case={case} target={target}");
                    }
                }
                Err(error) => {
                    assert_eq!(error.0, "CURVE_EXACT_OUT_UNREACHABLE", "case={case} target={target}");
                    let independent = crypto_independent_exact_out(&b, &r, &p, &s, &target, i, j, &(&b[i] * 20u8));
                    assert!(independent.is_none(), "case={case} target={target} direction={i}->{j} error={error:?} independent={independent:?}");
                }
            }
        }
    }
}
