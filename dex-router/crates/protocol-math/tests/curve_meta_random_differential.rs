#![allow(clippy::too_many_arguments)]

//! Fixed-seed differential coverage for the Curve meta and StableSwap-NG state
//! helpers.  The arithmetic in this file is deliberately kept in the test
//! crate.  The old invariant/`get_y` iteration is shared through the existing
//! independent reference module, while the meta composition, liquidity
//! accounting, NG dynamic fee and stored-rate boundaries are re-derived here.

use num_bigint::{BigInt, BigUint, Sign};
use num_traits::{One, Signed, ToPrimitive, Zero};
use serde_json::Value;
use std::panic::{catch_unwind, AssertUnwindSafe};
use xone_protocol_math::{curve_multi, curve_ng};

type N = BigUint;
const P: u64 = 1_000_000_000_000_000_000;
const FD: u64 = 10_000_000_000;
const AP: u64 = 100;

#[path = "curve_random_differential/reference.rs"]
mod reference;

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
    fn decimals(&mut self) -> u32 {
        6 + (self.next() % 13) as u32
    }
    fn target_xp(&mut self) -> N {
        let exp = self.next() % 4;
        let mantissa = 1 + self.next() % 1000;
        N::from(mantissa) * N::from(10u64).pow((18 + exp) as u32)
    }
    fn rate(&mut self, decimals: u32) -> N {
        let base = N::from(10u8).pow(36 - decimals);
        let multiplier = 5 + self.next() % 16;
        base * multiplier / 10u8
    }
    fn raw_for_xp(&mut self, rate: &N) -> N {
        let raw = self.target_xp() * P / rate;
        raw.max(N::one())
    }
    fn amp(&mut self) -> N {
        match self.next() % 12 {
            0 => N::from(100u64),
            1 => N::from(100_000_000u64 - 1),
            _ => {
                let exp = 2 + self.next() % 6;
                let mantissa = 1 + self.next() % 99;
                (N::from(mantissa) * N::from(10u64).pow(exp as u32))
                    .min(N::from(99_999_999u64))
                    .max(N::from(100u64))
            }
        }
    }
    fn fee(&mut self) -> N {
        match self.next() % 16 {
            0 => N::zero(),
            1 => N::from(FD),
            _ => N::from(self.next() % (FD + 1)),
        }
    }
    fn admin_fee(&mut self) -> N {
        match self.next() % 16 {
            0 => N::zero(),
            1 => N::from(FD),
            _ => N::from(self.next() % (FD + 1)),
        }
    }
    fn amount(&mut self, reserve: &N) -> N {
        let class = (self.next() % 12) as usize;
        self.amount_class(reserve, class)
    }
    fn amount_class(&mut self, reserve: &N, class: usize) -> N {
        match class {
            0 => (reserve / 1000u64).max(N::one()),
            1 => reserve - N::one(),
            2 => reserve.clone(),
            3 => reserve + N::one(),
            _ => {
                let exp = self.next() % 4;
                let mantissa = 1 + self.next() % 1000;
                (N::from(mantissa) * N::from(10u64).pow(exp as u32) * reserve / N::from(1000u64))
                    .max(N::one())
            }
        }
    }
    fn admin_balance(&mut self, reserve: &N) -> N {
        reserve * (self.next() % 1001) / 10_000u64
    }
}

fn n(v: &Value) -> N {
    v.as_str().unwrap().parse().unwrap()
}
fn big(value: &str) -> N {
    value.parse().unwrap()
}
fn ns(v: &Value) -> Vec<N> {
    v.as_array().unwrap().iter().map(n).collect()
}
fn abs_diff(a: &N, b: &N) -> N {
    if a >= b {
        a - b
    } else {
        b - a
    }
}
fn norm(b: &[N], r: &[N]) -> Vec<N> {
    b.iter().zip(r).map(|(x, y)| x * y / P).collect()
}

fn invariant_extended(xp: &[N], amp: &N, ng: bool) -> Result<N, String> {
    let sum = xp.iter().fold(N::zero(), |acc, value| acc + value);
    if sum.is_zero() {
        return Ok(sum);
    }
    let n = N::from(xp.len() as u64);
    let ann = amp * &n;
    let mut d = sum.clone();
    for _ in 0..1024 {
        let mut dp = d.clone();
        for x in xp {
            if ng {
                dp = dp * &d / x;
            } else {
                dp = dp * &d / (x * &n);
            }
        }
        if ng {
            dp /= n.pow(xp.len() as u32);
        }
        let old = d.clone();
        let numerator = ((&ann * &sum / AP) + &dp * &n) * &d;
        let denominator = ((&ann - AP) * &d / AP) + N::from((xp.len() + 1) as u64) * dp;
        if denominator.is_zero() {
            return Err("CURVE_DIVISION_BY_ZERO".into());
        }
        d = numerator / denominator;
        if abs_diff(&d, &old) <= N::one() {
            return Ok(d);
        }
    }
    Err(if ng {
        "CURVE_NG_D_DID_NOT_CONVERGE"
    } else {
        "CURVE_D_DID_NOT_CONVERGE"
    }
    .into())
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct RefQuote {
    out: N,
    next: Vec<N>,
    fee: N,
    admin: N,
}

fn meta_ref(
    b: &[N],
    amp: &N,
    mr: &N,
    vp: &N,
    fee: &N,
    admin: &N,
    input: &N,
    i: usize,
    j: usize,
) -> RefQuote {
    let q = reference::old_quote(b, amp, &[mr.clone(), vp.clone()], fee, admin, input, i, j);
    RefQuote {
        out: q.out,
        next: q.next,
        fee: q.fee_raw,
        admin: q.admin_raw,
    }
}

fn try_meta_ref(
    b: &[N],
    amp: &N,
    mr: &N,
    vp: &N,
    fee: &N,
    admin: &N,
    input: &N,
    i: usize,
    j: usize,
) -> Result<RefQuote, String> {
    catch_unwind(AssertUnwindSafe(|| {
        meta_ref(b, amp, mr, vp, fee, admin, input, i, j)
    }))
    .map_err(|_| "CURVE_D_DID_NOT_CONVERGE".to_owned())
}

fn solve_y_d_ref(amp: &N, index: usize, xp: &[N], d: &N) -> N {
    let n = N::from(xp.len() as u64);
    let ann = amp * &n;
    let mut sum = N::zero();
    let mut c = d.clone();
    for (k, v) in xp.iter().enumerate() {
        if k == index {
            continue;
        }
        sum += v;
        c = &c * d / (v * &n);
    }
    c = &c * d * AP / (&ann * &n);
    let b = sum + d * AP / &ann;
    let mut y = d.clone();
    for _ in 0..255 {
        let old = y.clone();
        y = (&y * &y + &c) / (&y * 2u8 + &b - d);
        if abs_diff(&y, &old) <= N::one() {
            return y;
        }
    }
    panic!("reference get_y_D did not converge")
}

fn base_add_ref(
    b: &[N],
    ab: &[N],
    rates: &[N],
    amp: &N,
    fee: &N,
    admin: &N,
    supply: &N,
    input: &N,
    index: usize,
) -> curve_multi::BaseLiquidityQuote {
    let d0 = reference::invariant(&norm(b, rates), amp, false);
    let mut nb = b.to_vec();
    nb[index] += input;
    let d1 = reference::invariant(&norm(&nb, rates), amp, false);
    let ncoins = N::from(b.len() as u64);
    let base_fee = fee * &ncoins / (N::from(4u8) * N::from((b.len() - 1) as u64));
    let mut fees = vec![N::zero(); b.len()];
    let mut next_ab = ab.to_vec();
    let mut adjusted = nb.clone();
    let mut admin_amount = N::zero();
    for k in 0..b.len() {
        let ideal = &d1 * &b[k] / &d0;
        let diff = abs_diff(&ideal, &adjusted[k]);
        fees[k] = &base_fee * diff / FD;
        let ap = &fees[k] * admin / FD;
        admin_amount += &ap;
        next_ab[k] += &ap;
        adjusted[k] -= &fees[k];
        nb[k] -= &ap;
    }
    let d2 = reference::invariant(&norm(&adjusted, rates), amp, false);
    if d2 <= d0 {
        panic!("CURVE_INPUT_DUST");
    }
    let minted = supply * (d2 - d0.clone()) / d0;
    if minted.is_zero() {
        panic!("CURVE_INPUT_DUST");
    }
    curve_multi::BaseLiquidityQuote {
        amount_in: input.clone(),
        amount_out: minted.clone(),
        next_balances: nb,
        next_admin_balances: next_ab,
        next_total_supply: supply + minted,
        fee_amounts: fees,
        admin_fee_amount: admin_amount,
    }
}

fn panic_error_code(payload: Box<dyn std::any::Any + Send>) -> String {
    let text = payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or_default();
    if text.contains("CURVE_INPUT_DUST") {
        "CURVE_INPUT_DUST".to_owned()
    } else if text.contains("CURVE_BASE_INVALID_BURN") {
        "CURVE_BASE_INVALID_BURN".to_owned()
    } else if text.contains("did not converge") {
        "CURVE_D_DID_NOT_CONVERGE".to_owned()
    } else {
        "CURVE_UINT256_UNDERFLOW".to_owned()
    }
}

fn try_base_add_ref(
    b: &[N],
    ab: &[N],
    rates: &[N],
    amp: &N,
    fee: &N,
    admin: &N,
    supply: &N,
    input: &N,
    index: usize,
) -> Result<curve_multi::BaseLiquidityQuote, String> {
    catch_unwind(AssertUnwindSafe(|| {
        base_add_ref(b, ab, rates, amp, fee, admin, supply, input, index)
    }))
    .map_err(panic_error_code)
}

fn base_remove_ref(
    b: &[N],
    ab: &[N],
    rates: &[N],
    amp: &N,
    fee: &N,
    admin: &N,
    supply: &N,
    burn: &N,
    index: usize,
) -> curve_multi::BaseLiquidityQuote {
    let xp = norm(b, rates);
    let d0 = reference::invariant(&xp, amp, false);
    let burned = burn * &d0 / supply;
    if burned.is_zero() {
        panic!("CURVE_INPUT_DUST");
    }
    let d1 = &d0 - &burned;
    let y = solve_y_d_ref(amp, index, &xp, &d1);
    let ncoins = N::from(b.len() as u64);
    let base_fee = fee * &ncoins / (N::from(4u8) * N::from((b.len() - 1) as u64));
    let mut reduced = xp.clone();
    let mut fees = vec![N::zero(); b.len()];
    for k in 0..b.len() {
        let expected = if k == index {
            &xp[k] * &d1 / &d0 - &y
        } else {
            &xp[k] - &xp[k] * &d1 / &d0
        };
        let fxp = &base_fee * expected / FD;
        fees[k] = &fxp * P / &rates[k];
        reduced[k] -= fxp;
    }
    let ry = solve_y_d_ref(amp, index, &reduced, &d1);
    if reduced[index] <= &ry + 1u8 {
        panic!("CURVE_INPUT_DUST");
    }
    let dy_xp = &reduced[index] - &ry - 1u8;
    let dy = &dy_xp * P / &rates[index];
    if dy.is_zero() {
        panic!("CURVE_INPUT_DUST");
    }
    let dy0 = (&xp[index] - &y) * P / &rates[index];
    let admin_amount = (&dy0 - &dy) * admin / FD;
    let mut nb = b.to_vec();
    let mut na = ab.to_vec();
    na[index] += &admin_amount;
    nb[index] -= &dy + &admin_amount;
    curve_multi::BaseLiquidityQuote {
        amount_in: burn.clone(),
        amount_out: dy,
        next_balances: nb,
        next_admin_balances: na,
        next_total_supply: supply - burn,
        fee_amounts: fees,
        admin_fee_amount: admin_amount,
    }
}

fn try_base_remove_ref(
    b: &[N],
    ab: &[N],
    rates: &[N],
    amp: &N,
    fee: &N,
    admin: &N,
    supply: &N,
    burn: &N,
    index: usize,
) -> Result<curve_multi::BaseLiquidityQuote, String> {
    catch_unwind(AssertUnwindSafe(|| {
        base_remove_ref(b, ab, rates, amp, fee, admin, supply, burn, index)
    }))
    .map_err(panic_error_code)
}

fn assert_base(a: &curve_multi::BaseLiquidityQuote, b: &curve_multi::BaseLiquidityQuote) {
    assert_eq!(a.amount_in, b.amount_in);
    assert_eq!(a.amount_out, b.amount_out);
    assert_eq!(a.next_balances, b.next_balances);
    assert_eq!(a.next_admin_balances, b.next_admin_balances);
    assert_eq!(a.next_total_supply, b.next_total_supply);
    assert_eq!(a.fee_amounts, b.fee_amounts);
    assert_eq!(a.admin_fee_amount, b.admin_fee_amount);
}

fn minimum_input_bounded(target: &N, upper: &N, mut quote: impl FnMut(&N) -> N) -> N {
    let mut low = N::one();
    let mut high = upper.clone();
    while low < high {
        let mid = (&low + &high) >> 1usize;
        if quote(&mid) < *target {
            low = mid + 1u8;
        } else {
            high = mid;
        }
    }
    assert!(quote(&low) >= *target);
    low
}

fn output_at(input: &N, quote: &mut impl FnMut(&N) -> N) -> N {
    if input.is_zero() {
        return N::zero();
    }
    catch_unwind(AssertUnwindSafe(|| quote(input))).unwrap_or_default()
}

fn crossing_values(target: &N, input: &N, quote: &mut impl FnMut(&N) -> N) -> (N, N) {
    let at_input = output_at(input, quote);
    let before_input = if input.is_one() {
        N::zero()
    } else {
        output_at(&(input - 1u8), quote)
    };
    assert!(
        at_input >= *target,
        "exact-out crossing is above target: input={input} output={at_input} target={target}"
    );
    assert!(
        before_input < *target,
        "exact-out predecessor already reaches target: input={input} predecessor_output={before_input} target={target}"
    );
    (at_input, before_input)
}

/// Prove a mismatch with two independently found crossings.  If e < x, then
/// e <= x-1 and out(e) > out(x-1).  The reverse ordering gives the symmetric
/// witness.  This avoids relying on a finite search window around either point.
fn two_crossing_proof(target: &N, x: &N, e: &N, mut quote: impl FnMut(&N) -> N) -> (N, N, N, N) {
    let (out_x, out_x_prev) = crossing_values(target, x, &mut quote);
    let (out_e, out_e_prev) = crossing_values(target, e, &mut quote);
    assert_ne!(x, e, "two-crossing proof requires distinct inputs");
    if e < x {
        assert!(out_e > out_x_prev);
    } else {
        assert!(out_x > out_e_prev);
    }
    (out_x, out_x_prev, out_e, out_e_prev)
}

fn production_style_minimum(target: &N, mut quote: impl FnMut(&N) -> N) -> N {
    let maximum = (N::one() << 256usize) - 1u8;
    let mut low = N::one();
    let mut high = N::one();
    while output_at(&high, &mut quote) < *target {
        if high == maximum {
            return high;
        }
        low = &high + 1u8;
        high = (&high << 1usize).min(maximum.clone());
    }
    while low < high {
        let mid = (&low + &high) >> 1usize;
        if output_at(&mid, &mut quote) < *target {
            low = mid + 1u8;
        } else {
            high = mid;
        }
    }
    low
}

fn prove_unreachable_after_search(target: &N, expected_input: &N, mut quote: impl FnMut(&N) -> N) {
    let (out_e, _) = crossing_values(target, expected_input, &mut quote);
    if out_e > *target {
        return;
    }
    let search_input = production_style_minimum(target, &mut quote);
    let (out_x, _, _, _) = two_crossing_proof(target, &search_input, expected_input, quote);
    assert!(
        out_x > *target,
        "unreachable exact-out search did not skip target: x={search_input} output={out_x} target={target} e={expected_input}"
    );
}

fn underlying_ref(
    mb: &[N],
    mab: &[N],
    mr: &[N],
    ma: &N,
    mf: &N,
    mad: &N,
    base: &curve_multi::BaseLiquidityState,
    input: &N,
    i: usize,
    j: usize,
) -> curve_multi::MetaUnderlyingQuote {
    let mut next_mb = mb.to_vec();
    let mut next_mab = mab.to_vec();
    match curve_multi::meta_underlying_boundary(i, j).unwrap() {
        curve_multi::MetaUnderlyingBoundary::BaseExchange {
            index_in,
            index_out,
        } => {
            let q = reference::old_quote(
                &base.balances,
                &base.amplification,
                &base.rates,
                &base.fee,
                &base.admin_fee,
                input,
                index_in,
                index_out,
            );
            let mut na = base.admin_balances.clone();
            na[index_out] += &q.admin_raw;
            let mut fees = vec![N::zero(); 3];
            fees[index_out] = q.fee_raw.clone();
            return curve_multi::MetaUnderlyingQuote {
                amount_in: input.clone(),
                amount_out: q.out,
                next_meta_balances: next_mb,
                next_meta_admin_balances: next_mab,
                next_base_balances: q.next,
                next_base_admin_balances: na,
                next_base_total_supply: base.total_supply.clone(),
                base_fee_amounts: fees,
                meta_fee_amount: N::zero(),
                base_admin_fee_amount: q.admin_raw,
                meta_admin_fee_amount: N::zero(),
            };
        }
        curve_multi::MetaUnderlyingBoundary::BaseDepositThenMeta { base_index } => {
            let dep = base_add_ref(
                &base.balances,
                &base.admin_balances,
                &base.rates,
                &base.amplification,
                &base.fee,
                &base.admin_fee,
                &base.total_supply,
                input,
                base_index,
            );
            let mq = meta_ref(mb, ma, &mr[0], &mr[1], mf, mad, &dep.amount_out, 1, 0);
            next_mb = mq.next.clone();
            next_mab[0] += &mq.admin;
            return curve_multi::MetaUnderlyingQuote {
                amount_in: input.clone(),
                amount_out: mq.out,
                next_meta_balances: next_mb,
                next_meta_admin_balances: next_mab,
                next_base_balances: dep.next_balances,
                next_base_admin_balances: dep.next_admin_balances,
                next_base_total_supply: dep.next_total_supply,
                base_fee_amounts: dep.fee_amounts,
                meta_fee_amount: mq.fee,
                base_admin_fee_amount: dep.admin_fee_amount,
                meta_admin_fee_amount: mq.admin,
            };
        }
        curve_multi::MetaUnderlyingBoundary::MetaThenBaseWithdraw { base_index } => {
            let mq = meta_ref(mb, ma, &mr[0], &mr[1], mf, mad, input, 0, 1);
            let wd = base_remove_ref(
                &base.balances,
                &base.admin_balances,
                &base.rates,
                &base.amplification,
                &base.fee,
                &base.admin_fee,
                &base.total_supply,
                &mq.out,
                base_index,
            );
            next_mb = mq.next.clone();
            next_mab[1] += &mq.admin;
            return curve_multi::MetaUnderlyingQuote {
                amount_in: input.clone(),
                amount_out: wd.amount_out,
                next_meta_balances: next_mb,
                next_meta_admin_balances: next_mab,
                next_base_balances: wd.next_balances,
                next_base_admin_balances: wd.next_admin_balances,
                next_base_total_supply: wd.next_total_supply,
                base_fee_amounts: wd.fee_amounts,
                meta_fee_amount: mq.fee,
                base_admin_fee_amount: wd.admin_fee_amount,
                meta_admin_fee_amount: mq.admin,
            };
        }
    }
}

fn try_underlying_ref(
    mb: &[N],
    mab: &[N],
    mr: &[N],
    ma: &N,
    mf: &N,
    mad: &N,
    base: &curve_multi::BaseLiquidityState,
    input: &N,
    i: usize,
    j: usize,
) -> Result<curve_multi::MetaUnderlyingQuote, String> {
    if let Ok(curve_multi::MetaUnderlyingBoundary::MetaThenBaseWithdraw { .. }) =
        curve_multi::meta_underlying_boundary(i, j)
    {
        let meta = meta_ref(mb, ma, &mr[0], &mr[1], mf, mad, input, 0, 1);
        if meta.out >= base.total_supply {
            return Err("CURVE_BASE_INVALID_BURN".to_owned());
        }
    }
    catch_unwind(AssertUnwindSafe(|| {
        underlying_ref(mb, mab, mr, ma, mf, mad, base, input, i, j)
    }))
    .map_err(panic_error_code)
}

fn assert_underlying(a: &curve_multi::MetaUnderlyingQuote, b: &curve_multi::MetaUnderlyingQuote) {
    assert_eq!(a.amount_in, b.amount_in);
    assert_eq!(a.amount_out, b.amount_out);
    assert_eq!(a.next_meta_balances, b.next_meta_balances);
    assert_eq!(a.next_meta_admin_balances, b.next_meta_admin_balances);
    assert_eq!(a.next_base_balances, b.next_base_balances);
    assert_eq!(a.next_base_admin_balances, b.next_base_admin_balances);
    assert_eq!(a.next_base_total_supply, b.next_base_total_supply);
    assert_eq!(a.base_fee_amounts, b.base_fee_amounts);
    assert_eq!(a.meta_fee_amount, b.meta_fee_amount);
    assert_eq!(a.base_admin_fee_amount, b.base_admin_fee_amount);
    assert_eq!(a.meta_admin_fee_amount, b.meta_admin_fee_amount);
}

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../../test/contracts/curve-meta-direct.json"
    ))
    .unwrap()
}

#[test]
fn meta_reference_corpus_and_all_boundary_indices() {
    let d = fixture();
    assert_eq!(d["scenarios"].as_array().unwrap().len(), 4);
    let mut cases = 0;
    for s in d["scenarios"].as_array().unwrap() {
        for row in s["steps"].as_array().unwrap() {
            let b = ns(&row["balances"]);
            let input = n(&row["input"]);
            let i = row["index_in"].as_u64().unwrap() as usize;
            let j = row["index_out"].as_u64().unwrap() as usize;
            let rf = meta_ref(
                &b,
                &n(&row["amp"]),
                &n(&row["meta_rate"]),
                &n(&row["base_virtual_price"]),
                &n(&row["fee"]),
                &n(&row["admin_fee"]),
                &input,
                i,
                j,
            );
            let q = curve_multi::quote_meta_exact_in(
                &b,
                &n(&row["amp"]),
                &n(&row["meta_rate"]),
                &n(&row["base_virtual_price"]),
                &n(&row["fee"]),
                &n(&row["admin_fee"]),
                &input,
                i,
                j,
            )
            .unwrap();
            assert_eq!(q.amount_out, rf.out);
            assert_eq!(q.next_balances, rf.next);
            assert_eq!(q.fee_amount, rf.fee);
            assert_eq!(q.admin_fee_amount, rf.admin);
            cases += 1;
        }
    }
    assert_eq!(cases, 32);
    for i in 0..4 {
        for j in 0..4 {
            if i != j {
                let boundary = curve_multi::meta_underlying_boundary(i, j).unwrap();
                match (i, j, boundary) {
                    (
                        0,
                        out,
                        curve_multi::MetaUnderlyingBoundary::MetaThenBaseWithdraw { base_index },
                    ) if base_index == out - 1 => {}
                    (
                        input,
                        0,
                        curve_multi::MetaUnderlyingBoundary::BaseDepositThenMeta { base_index },
                    ) if base_index == input - 1 => {}
                    (
                        input,
                        out,
                        curve_multi::MetaUnderlyingBoundary::BaseExchange {
                            index_in,
                            index_out,
                        },
                    ) if index_in == input - 1 && index_out == out - 1 => {}
                    _ => panic!("boundary mapping mismatch for ({i},{j})"),
                }
            }
        }
    }
}

#[test]
fn meta_random_exact_in_out_and_base_liquidity_full_state() {
    let mut rng = Rng(0x6d6574615f72616e);
    let mut in_ok = 0usize;
    let mut out_ok = 0usize;
    let mut min_ok = 0usize;
    let mut lower_checks = 0usize;
    let mut amount_classes = [0usize; 4];
    for k in 0..240 {
        let decimals = rng.decimals();
        let mr = rng.rate(decimals);
        let vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let b = vec![rng.raw_for_xp(&mr), rng.raw_for_xp(&vp)];
        let amp = rng.amp();
        let fee = rng.fee();
        let admin = rng.admin_fee();
        let i = (rng.next() % 2) as usize;
        let j = 1 - i;
        let amount_class = k % 4;
        let input = rng.amount_class(&b[i], amount_class);
        amount_classes[amount_class] += 1;
        let production =
            curve_multi::quote_meta_exact_in(&b, &amp, &mr, &vp, &fee, &admin, &input, i, j);
        match try_meta_ref(&b, &amp, &mr, &vp, &fee, &admin, &input, i, j) {
            Err(reference_error) => match production {
                Err(error) => assert_eq!(error.0, reference_error),
                Ok(_) => panic!("reference rejected while production succeeded"),
            },
            Ok(rf) => match (production, rf.out.is_zero()) {
                (Ok(q), false) => {
                    assert_eq!(q.amount_out, rf.out);
                    assert_eq!(q.next_balances, rf.next);
                    assert_eq!(q.fee_amount, rf.fee);
                    assert_eq!(q.admin_fee_amount, rf.admin);
                    in_ok += 1;
                    let qo = curve_multi::quote_meta_exact_out(
                        &b, &amp, &mr, &vp, &fee, &admin, &rf.out, i, j,
                    )
                    .unwrap();
                    let replay = meta_ref(&b, &amp, &mr, &vp, &fee, &admin, &qo.amount_in, i, j);
                    let expected_input = minimum_input_bounded(&rf.out, &input, |candidate| {
                        meta_ref(&b, &amp, &mr, &vp, &fee, &admin, candidate, i, j).out
                    });
                    assert_eq!(qo.amount_in, expected_input);
                    assert_eq!(qo.amount_out, rf.out);
                    assert_eq!(qo.next_balances, replay.next);
                    assert_eq!(qo.fee_amount, replay.fee);
                    assert_eq!(qo.admin_fee_amount, replay.admin);
                    out_ok += 1;
                    min_ok += 1;
                    if lower_checks < 200 && qo.amount_in > N::one() {
                        let previous = &qo.amount_in - 1u8;
                        let below = curve_multi::quote_meta_exact_in(
                            &b, &amp, &mr, &vp, &fee, &admin, &previous, i, j,
                        );
                        match below {
                            Ok(value) => assert!(value.amount_out < rf.out),
                            Err(error) => assert_eq!(error.0, "CURVE_INPUT_DUST"),
                        }
                        lower_checks += 1;
                    }
                }
                (Err(e), true) => assert_eq!(e.0, "CURVE_INPUT_DUST"),
                (Ok(q), true) => {
                    assert_eq!(q.amount_out, rf.out);
                    assert_eq!(q.next_balances, rf.next);
                    assert_eq!(q.fee_amount, rf.fee);
                    assert_eq!(q.admin_fee_amount, rf.admin);
                }
                (Err(e), false) => panic!("production rejected accepted meta quote: {e:?}"),
            },
        }
    }
    assert!(
        in_ok >= 200 && out_ok >= 200 && min_ok >= 200,
        "meta successful samples in={in_ok} out={out_ok} min={min_ok}"
    );
    assert!(amount_classes.iter().all(|count| *count >= 50));
    assert!(
        lower_checks >= 200,
        "meta lower-input checks={lower_checks}"
    );

    let b = vec![N::from(10u64).pow(24); 3];
    let rates = vec![N::from(P), N::from(P), N::from(P)];
    let amp = N::from(10_000u64);
    let fee = N::from(4_000_000u64);
    let admin = N::from(5_000_000_000u64);
    let supply = N::from(3u64) * N::from(10u64).pow(24);
    let ab = vec![N::zero(); 3];
    for index in 0..3 {
        let input = N::from(10u64).pow(18);
        let got = curve_multi::quote_base_add_liquidity_one_coin(
            &b, &ab, &rates, &amp, &fee, &admin, &supply, &input, index,
        )
        .unwrap();
        assert_base(
            &got,
            &base_add_ref(&b, &ab, &rates, &amp, &fee, &admin, &supply, &input, index),
        );
        let burn = N::from(10u64).pow(18);
        let got = curve_multi::quote_base_remove_liquidity_one_coin(
            &b, &ab, &rates, &amp, &fee, &admin, &supply, &burn, index,
        )
        .unwrap();
        assert_base(
            &got,
            &base_remove_ref(&b, &ab, &rates, &amp, &fee, &admin, &supply, &burn, index),
        );
    }
    let mut rng = Rng(0x626173655f72616e);
    let mut add_ok = 0usize;
    let mut remove_ok = 0usize;
    let mut add_by_index = [0usize; 3];
    let mut remove_by_index = [0usize; 3];
    let mut rejected_states = 0usize;
    let mut rejected = 0usize;
    let mut small_add_success = 0usize;
    let mut small_add_dust = 0usize;
    let mut small_remove_success = 0usize;
    let mut small_remove_dust = 0usize;
    for _ in 0..600 {
        if add_ok >= 200
            && remove_ok >= 200
            && add_by_index.iter().all(|count| *count >= 60)
            && remove_by_index.iter().all(|count| *count >= 60)
        {
            break;
        }
        let amp = rng.amp();
        let mut rates = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            rates.push(rng.rate(decimals));
        }
        let balances: Vec<N> = rates.iter().map(|rate| rng.raw_for_xp(rate)).collect();
        let d = match invariant_extended(&norm(&balances, &rates), &amp, false) {
            Ok(value) => value,
            Err(reference_error) => {
                let supply = N::from(10u64).pow(24);
                let probe = curve_multi::quote_base_add_liquidity_one_coin(
                    &balances,
                    &vec![N::zero(); 3],
                    &rates,
                    &amp,
                    &N::zero(),
                    &N::zero(),
                    &supply,
                    &N::one(),
                    0,
                );
                match probe {
                    Err(error) => assert_eq!(error.0, reference_error),
                    Ok(_) => {
                        panic!("reference D did not converge while production accepted the state")
                    }
                }
                rejected_states += 1;
                continue;
            }
        };
        let virtual_price = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let supply = &d * P / virtual_price;
        let fee = rng.fee();
        let admin = rng.admin_fee();
        let admins: Vec<N> = balances
            .iter()
            .map(|balance| rng.admin_balance(balance))
            .collect();
        let index = (rng.next() % 3) as usize;
        if small_add_success + small_add_dust < 100 {
            let exponent = if small_add_success + small_add_dust < 10 {
                0
            } else {
                rng.next() % balances[index].bits().max(1)
            };
            let small = N::one() << exponent as usize;
            let actual = curve_multi::quote_base_add_liquidity_one_coin(
                &balances, &admins, &rates, &amp, &fee, &admin, &supply, &small, index,
            );
            match (
                try_base_add_ref(
                    &balances, &admins, &rates, &amp, &fee, &admin, &supply, &small, index,
                ),
                actual,
            ) {
                (Ok(expected), Ok(got)) => {
                    assert_base(&got, &expected);
                    small_add_success += 1;
                }
                (Err(expected), Err(got)) => {
                    assert_eq!(got.0, expected);
                    if got.0 == "CURVE_INPUT_DUST" {
                        small_add_dust += 1;
                    }
                }
                (Err(expected), Ok(_)) => panic!("small base add reference rejected {expected}"),
                (Ok(_), Err(got)) => panic!("small base add production rejected {got:?}"),
            }
        }
        let amount = rng.amount(&balances[index]).max(&balances[index] / 100u8);
        let got = curve_multi::quote_base_add_liquidity_one_coin(
            &balances, &admins, &rates, &amp, &fee, &admin, &supply, &amount, index,
        );
        match (
            try_base_add_ref(
                &balances, &admins, &rates, &amp, &fee, &admin, &supply, &amount, index,
            ),
            got,
        ) {
            (Ok(reference), Ok(actual)) => {
                assert_base(&actual, &reference);
                add_ok += 1;
                add_by_index[index] += 1;
            }
            (Err(code), Err(error)) => assert_eq!(error.0, code),
            (Err(code), Ok(_)) => {
                panic!("base add reference {code} rejected while production succeeded")
            }
            (Ok(_), Err(error)) => {
                panic!("base add production rejected accepted reference: {error:?}")
            }
        }
        let burn = rng.amount(&supply).min(&supply - 1u8).max(&supply / 100u8);
        let got = curve_multi::quote_base_remove_liquidity_one_coin(
            &balances, &admins, &rates, &amp, &fee, &admin, &supply, &burn, index,
        );
        match (
            try_base_remove_ref(
                &balances, &admins, &rates, &amp, &fee, &admin, &supply, &burn, index,
            ),
            got,
        ) {
            (Ok(reference), Ok(actual)) => {
                assert_base(&actual, &reference);
                remove_ok += 1;
                remove_by_index[index] += 1;
            }
            (Err(code), Err(error)) => assert_eq!(error.0, code),
            (Err(code), Ok(_)) => {
                panic!("base remove reference {code} rejected while production succeeded")
            }
            (Ok(_), Err(error)) => {
                panic!("base remove production rejected accepted reference: {error:?}")
            }
        }
        if small_remove_success + small_remove_dust < 100 {
            let exponent = if small_remove_success + small_remove_dust < 10 {
                0
            } else {
                rng.next() % supply.bits().max(1)
            };
            let small = (N::one() << exponent as usize).min(&supply - 1u8);
            let actual = curve_multi::quote_base_remove_liquidity_one_coin(
                &balances, &admins, &rates, &amp, &fee, &admin, &supply, &small, index,
            );
            match (
                try_base_remove_ref(
                    &balances, &admins, &rates, &amp, &fee, &admin, &supply, &small, index,
                ),
                actual,
            ) {
                (Ok(expected), Ok(got)) => {
                    assert_base(&got, &expected);
                    small_remove_success += 1;
                }
                (Err(expected), Err(got)) => {
                    assert_eq!(got.0, expected);
                    if got.0 == "CURVE_INPUT_DUST" {
                        small_remove_dust += 1;
                    }
                }
                (Err(expected), Ok(_)) => panic!("small base remove reference rejected {expected}"),
                (Ok(_), Err(got)) => panic!("small base remove production rejected {got:?}"),
            }
        }
        rejected += 1;
    }
    assert!(add_ok >= 200 && remove_ok >= 200);
    assert!(add_by_index.iter().all(|count| *count >= 60));
    assert!(remove_by_index.iter().all(|count| *count >= 60));
    assert!(small_add_success > 0 && small_add_dust > 0);
    assert!(small_remove_success > 0 && small_remove_dust > 0);
    eprintln!("base add_by_index={add_by_index:?} remove_by_index={remove_by_index:?} attempts={rejected} rejected_states={rejected_states}");
    eprintln!(
        "meta direct exact_in={in_ok} exact_out={out_ok} base_add={add_ok} base_remove={remove_ok} amount_classes={amount_classes:?}"
    );
}

fn dynamic_fee_ref(xi: &N, xj: &N, fee: &N, mult: &N) -> N {
    if mult <= &N::from(FD) {
        return fee.clone();
    }
    let sum = xi + xj;
    mult * fee / (((mult - FD) * 4u8 * xi * xj / (&sum * &sum)) + FD)
}

fn get_p_ref(xp: &[N], amp: &N, d: &N) -> Vec<N> {
    let n = N::from(xp.len() as u64);
    let ann = amp * &n;
    let mut dr = d / n.pow(xp.len() as u32);
    for x in xp {
        dr = &dr * d / x;
    }
    let xp0_a = &ann * &xp[0] / AP;
    let den = &xp0_a + &dr;
    xp.iter()
        .skip(1)
        .map(|x| P * (&xp0_a + &dr * &xp[0] / x) / &den)
        .collect()
}

fn pack_ref(spot: &N, ema: &N) -> N {
    spot | (ema << 128usize)
}

fn modulus_ref() -> N {
    N::one() << 256usize
}
fn wrap_ref(value: N) -> N {
    value % modulus_ref()
}
fn split_ref(value: &N) -> (N, N) {
    let mask = (N::one() << 128usize) - 1u8;
    (value & &mask, value >> 128usize)
}
fn z_ref(s: &str) -> BigInt {
    s.parse().unwrap()
}
fn signed_ref(value: BigInt) -> BigInt {
    let m = BigInt::from(modulus_ref());
    let half = BigInt::from(N::one() << 255usize);
    let v = ((value % &m) + &m) % &m;
    if v >= half {
        v - m
    } else {
        v
    }
}
fn unsigned_ref(value: BigInt) -> N {
    let m = BigInt::from(modulus_ref());
    (((value % &m) + &m) % &m).to_biguint().unwrap()
}
fn sadd_ref(a: &BigInt, b: &BigInt) -> BigInt {
    signed_ref(a + b)
}
fn ssub_ref(a: &BigInt, b: &BigInt) -> BigInt {
    signed_ref(a - b)
}
fn smul_ref(a: &BigInt, b: &BigInt) -> BigInt {
    signed_ref(a * b)
}
fn sdiv_ref(a: &BigInt, b: &BigInt) -> BigInt {
    if b.is_zero() {
        BigInt::zero()
    } else {
        signed_ref(a / b)
    }
}
fn shl_ref(a: &BigInt, n: usize) -> BigInt {
    signed_ref(a << n)
}

fn wad_exp_ref(x: &BigInt) -> Result<N, String> {
    let half = BigInt::from(N::one() << 255usize);
    if x < &-&half || x >= &half {
        return Err("CURVE_NG_INT256_OVERFLOW".into());
    }
    if x <= &z_ref("-41446531673892822313") {
        return Ok(N::zero());
    }
    if x >= &z_ref("135305999368893231589") {
        return Err("CURVE_NG_WAD_EXP_OVERFLOW".into());
    }
    let mut value = sdiv_ref(&shl_ref(x, 78), &BigInt::from(5u8).pow(18));
    let ln2 = z_ref("54916777467707473351141471128");
    let k = sadd_ref(
        &sdiv_ref(&shl_ref(&value, 96), &ln2),
        &(BigInt::one() << 95usize),
    ) >> 96usize;
    value = ssub_ref(&value, &smul_ref(&k, &ln2));
    let y = sadd_ref(
        &(smul_ref(
            &sadd_ref(&value, &z_ref("1346386616545796478920950773328")),
            &value,
        ) >> 96usize),
        &z_ref("57155421227552351082224309758442"),
    );
    let p = sadd_ref(
        &smul_ref(
            &(sadd_ref(
                &(smul_ref(
                    &ssub_ref(
                        &sadd_ref(&y, &value),
                        &z_ref("94201549194550492254356042504812"),
                    ),
                    &y,
                ) >> 96usize),
                &z_ref("28719021644029726153956944680412240"),
            )),
            &value,
        ),
        &shl_ref(&z_ref("4385272521454847904659076985693276"), 96),
    );
    let mut q = sadd_ref(
        &(smul_ref(
            &ssub_ref(&value, &z_ref("2855989394907223263936484059900")),
            &value,
        ) >> 96usize),
        &z_ref("50020603652535783019961831881945"),
    );
    q = ssub_ref(
        &(smul_ref(&q, &value) >> 96usize),
        &z_ref("533845033583426703283633433725380"),
    );
    q = sadd_ref(
        &(smul_ref(&q, &value) >> 96usize),
        &z_ref("3604857256930695427073651918091429"),
    );
    q = ssub_ref(
        &(smul_ref(&q, &value) >> 96usize),
        &z_ref("14423608567350463180887372962807573"),
    );
    q = sadd_ref(
        &(smul_ref(&q, &value) >> 96usize),
        &z_ref("26449188498355588339934803723976023"),
    );
    let r = unsigned_ref(sdiv_ref(&p, &q));
    let shift = ssub_ref(&BigInt::from(195u16), &k);
    if shift.sign() == Sign::Minus {
        return Err("CURVE_NG_EXP_SHIFT_CONVERSION".into());
    }
    let product = wrap_ref(
        r * z_ref("3822833074963236453042738258902158003155416615667")
            .to_biguint()
            .unwrap(),
    );
    Ok(match shift.to_usize() {
        Some(n) if n < 256 => product >> n,
        _ => N::zero(),
    })
}

fn wad_exp_series_ref(x: &BigInt) -> N {
    let scale = BigInt::from(N::from(10u8).pow(45));
    let scaled_x = x * &scale / BigInt::from(P);
    let mut term = scale.clone();
    let mut sum = scale.clone();
    for n in 1..=512u32 {
        term = &term * &scaled_x / &scale / n;
        sum += &term;
        if term.clone().abs() <= BigInt::one() {
            break;
        }
    }
    if sum.sign() == Sign::Minus {
        N::zero()
    } else {
        (sum * BigInt::from(P) / scale)
            .to_biguint()
            .unwrap_or_default()
    }
}

fn moving_average_ref(packed: &N, window: u64, last: &N, now: u64) -> N {
    let (spot, ema) = split_ref(packed);
    let now_n = N::from(now);
    if last >= &now_n {
        return ema;
    }
    let dt = &now_n - last;
    let exponent = if window == 0 {
        N::zero()
    } else {
        (dt * P) / window
    };
    let alpha = wad_exp_ref(&-BigInt::from(exponent)).unwrap();
    let one_minus = N::from(P) - alpha.clone();
    (&spot * one_minus + &ema * alpha) / P
}

fn oracle_update_ref(xp: &[N], amp: &N, d: &N, state: &mut curve_ng::NgOracleState) {
    let (price_time, d_time) = split_ref(&state.ma_last_time);
    let spots = get_p_ref(xp, amp, d);
    for (index, spot) in spots.iter().enumerate() {
        if !spot.is_zero() {
            let ema = moving_average_ref(
                &state.last_prices_packed[index],
                state.ma_exp_time,
                &price_time,
                state.timestamp,
            );
            state.last_prices_packed[index] = pack_ref(&spot.clone().min(N::from(2 * P)), &ema);
        }
    }
    let ema_d = moving_average_ref(
        &state.last_d_packed,
        state.d_ma_time,
        &d_time,
        state.timestamp,
    );
    state.last_d_packed = pack_ref(d, &ema_d);
    let now = N::from(state.timestamp);
    state.ma_last_time = pack_ref(&price_time.max(now.clone()), &d_time.max(now));
}

fn ng_next_state_ref(
    state: &curve_ng::NgOracleState,
    b: &[N],
    rates: &[N],
    amp: &N,
    input: &N,
    i: usize,
    j: usize,
    rf: &reference::RefQuote,
) -> curve_ng::NgOracleState {
    let mut expected = state.clone();
    let raw = if state.live_balances.is_empty() {
        &state.stored_balances
    } else {
        &state.live_balances
    };
    expected.stored_balances[i] += input;
    expected.stored_balances[j] = &raw[j] - &rf.out;
    expected.admin_balances[j] += &rf.admin_raw;
    let xp0 = norm(b, rates);
    let d = reference::invariant(&xp0, amp, true);
    let x = &xp0[i] + input * &rates[i] / P;
    let y = reference::solve_y(i, j, &x, &xp0, amp, &d);
    let mut xp = xp0;
    xp[i] = x;
    xp[j] = y;
    oracle_update_ref(&xp, amp, &d, &mut expected);
    expected
}

fn continuous_state_ref(
    state: &mut curve_ng::NgOracleState,
    b: &[N],
    rates: &[N],
    amp: &N,
    input: &N,
    i: usize,
    j: usize,
) {
    let xp0 = norm(b, rates);
    let d = reference::invariant(&xp0, amp, true);
    let x = &xp0[i] + input * &rates[i] / P;
    let y = reference::solve_y(i, j, &x, &xp0, amp, &d);
    let mut xp = xp0;
    xp[i] = x;
    xp[j] = y;
    oracle_update_ref(&xp, amp, &d, state);
}

#[test]
fn ng_continuous_random_groups_compare_complete_next_state() {
    let mut rng = Rng(0x636f6e74696e756f);
    let mut groups = 0usize;
    let mut time_counts = [0usize; 4];
    let mut trades = 0usize;
    for group in 0..100 {
        let amp = rng.amp();
        let mut rates = Vec::with_capacity(3);
        let mut b = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            let target = rng.target_xp();
            b.push(target * P / &rate);
            rates.push(rate);
        }
        let mult = N::from(FD) + N::from(1 + rng.next() % (30 * FD));
        let fee_cap = N::from(5_000_000_000u64) * N::from(FD) / &mult;
        let fee = N::from(rng.next()) % (&fee_cap + 1u8);
        let admin_fee = rng.admin_fee();
        let admin_balances: Vec<N> = b.iter().map(|balance| rng.admin_balance(balance)).collect();
        let stored_balances: Vec<N> = b.iter().zip(&admin_balances).map(|(x, a)| x + a).collect();
        let timestamp = 10_000_000u64 + rng.next() % 1_000_000;
        let dt_class = group % 4;
        time_counts[dt_class] += 1;
        let initial_price_time = timestamp - rng.next() % 100_000;
        let initial_d_time = timestamp - rng.next() % 100_000;
        let mut state = curve_ng::NgOracleState {
            stored_balances,
            live_balances: Vec::new(),
            stlink_shares: None,
            admin_balances,
            last_prices_packed: (0..2)
                .map(|_| pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)))
                .collect(),
            last_d_packed: pack_ref(
                &(&N::from(rng.next()) * N::from(10u8).pow(18)),
                &N::from(rng.next() % P),
            ),
            ma_last_time: pack_ref(&N::from(initial_price_time), &N::from(initial_d_time)),
            ma_exp_time: 1 + rng.next() % (3 * 86_400),
            d_ma_time: 1 + rng.next() % (3 * 86_400),
            timestamp,
        };
        let trade_count = 4 + (rng.next() % 3) as usize;
        for _ in 0..trade_count {
            let i = (rng.next() % 3) as usize;
            let mut j = (rng.next() % 3) as usize;
            if i == j {
                j = (j + 1) % 3;
            }
            let input = (&b[i] / N::from(1000u64)).max(N::one());
            let rf = reference::ng_quote(&b, &amp, &rates, &fee, &admin_fee, &mult, &input, i, j);
            let dt = match dt_class {
                0 => 0,
                1 => 1,
                2 => 60 + rng.next() % 3_600,
                _ => 10 * 86_400 + rng.next() % 86_400,
            };
            state.timestamp += dt;
            let before = state.clone();
            let q = curve_ng::quote_full_exact_in(
                &b, &amp, &rates, &fee, &admin_fee, &mult, &input, i, j, &before,
            )
            .unwrap();
            assert!(!rf.out.is_zero());
            assert_eq!(q.amount_out, rf.out);
            assert_eq!(q.next_balances, rf.next);
            assert_eq!(q.admin_fee_amount, rf.admin_raw);
            let mut expected = before;
            expected.stored_balances[i] += &input;
            expected.stored_balances[j] -= &rf.out;
            expected.admin_balances[j] += &rf.admin_raw;
            continuous_state_ref(&mut expected, &b, &rates, &amp, &input, i, j);
            assert_eq!(q.next_state, expected);
            b = q.next_balances.clone();
            state = q.next_state;
            trades += 1;
        }
        groups += 1;
    }
    assert_eq!(groups, 100);
    assert!(time_counts.iter().all(|count| *count >= 20));
    eprintln!("NG continuous groups={groups} trades={trades} oracle_dt_counts={time_counts:?}");
}

#[test]
fn meta_underlying_random_all_index_pairs_and_exact_out() {
    let mut rng = Rng(0x756e6465726c7969);
    let mut in_ok = 0usize;
    let mut out_ok = 0usize;
    let mut non_monotonic = 0usize;
    let mut unreachable = 0usize;
    let mut rejected_states = 0usize;
    let mut lower_checks = 0usize;
    let mut pair_counts = [[0usize; 4]; 4];
    let pairs: Vec<(usize, usize)> = (0..4)
        .flat_map(|i| (0..4).filter_map(move |j| (i != j).then_some((i, j))))
        .collect();
    for k in 0..420 {
        if in_ok >= 200 && out_ok >= 200 && pairs.iter().all(|(i, j)| pair_counts[*i][*j] >= 20) {
            break;
        }
        let (i, j) = pairs[k % pairs.len()];
        let targeted_pair = pair_counts[i][j] < 20;
        let base_amp = if targeted_pair {
            N::from(10_000u64 + rng.next() % 90_000)
        } else {
            rng.amp()
        };
        let mut base_rates = Vec::with_capacity(3);
        let mut base_balances = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            let target = rng.target_xp();
            base_balances.push(target * P / &rate);
            base_rates.push(rate);
        }
        let base_d = match invariant_extended(&norm(&base_balances, &base_rates), &base_amp, false)
        {
            Ok(value) => value,
            Err(reference_error) => {
                let probe = curve_multi::quote_base_add_liquidity_one_coin(
                    &base_balances,
                    &vec![N::zero(); 3],
                    &base_rates,
                    &base_amp,
                    &N::zero(),
                    &N::zero(),
                    &N::from(10u64).pow(24),
                    &N::one(),
                    0,
                );
                match probe {
                    Err(error) => assert_eq!(error.0, reference_error),
                    Ok(_) => panic!("underlying reference D rejected while production accepted"),
                }
                rejected_states += 1;
                continue;
            }
        };
        let base_vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let base_admin_balances: Vec<N> = base_balances
            .iter()
            .map(|balance| rng.admin_balance(balance))
            .collect();
        let base = curve_multi::BaseLiquidityState {
            balances: base_balances,
            admin_balances: base_admin_balances,
            rates: base_rates,
            amplification: base_amp,
            fee: N::zero(),
            admin_fee: N::zero(),
            total_supply: &base_d * P / base_vp,
        };
        let meta_decimals = rng.decimals();
        let meta_rate = rng.rate(meta_decimals);
        let meta_vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let target0 = rng.target_xp();
        let target1 = rng.target_xp();
        let mb = vec![target0 * P / &meta_rate, target1 * P / &meta_vp];
        let mab: Vec<N> = mb
            .iter()
            .map(|balance| rng.admin_balance(balance))
            .collect();
        let mr = vec![meta_rate, meta_vp];
        let ma = if targeted_pair {
            N::from(10_000u64 + rng.next() % 90_000)
        } else {
            rng.amp()
        };
        let mf = rng.fee();
        let mad = rng.admin_fee();
        let input = if pair_counts[i][j] < 20 {
            if i == 0 {
                (&mb[0] / 4u8).max(N::one())
            } else {
                (&base.balances[i - 1] / 4u8).max(N::one())
            }
        } else if i == 0 {
            rng.amount(&mb[0]).max(&mb[0] / 10u8)
        } else {
            rng.amount(&base.balances[i - 1])
                .max(&base.balances[i - 1] / 10u8)
        };
        let production = curve_multi::quote_meta_underlying_exact_in(
            &mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j,
        );
        let rf = match try_underlying_ref(&mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j) {
            Err(reference_error) => {
                match production {
                    Err(error) => assert_eq!(error.0, reference_error),
                    Ok(_) => panic!("underlying reference rejected while production succeeded"),
                }
                continue;
            }
            Ok(value) => value,
        };
        let q = match production {
            Ok(value) => value,
            Err(error) => panic!(
                "underlying production rejected independent success pair=({i},{j}) input={input} code={}",
                error.0
            ),
        };
        assert_underlying(&q, &rf);
        in_ok += 1;
        pair_counts[i][j] += 1;
        if !q.amount_out.is_zero() {
            let exact_out = curve_multi::quote_meta_underlying_exact_out(
                &mb,
                &mab,
                &mr,
                &ma,
                &mf,
                &mad,
                &base,
                &q.amount_out,
                i,
                j,
            );
            let expected_input = minimum_input_bounded(&q.amount_out, &input, |candidate| {
                try_underlying_ref(&mb, &mab, &mr, &ma, &mf, &mad, &base, candidate, i, j)
                    .map(|value| value.amount_out)
                    .unwrap_or_else(|_| N::zero())
            });
            match exact_out {
                Ok(qo) => {
                    let mut lower_hits = 0usize;
                    let remaining_checks = 200usize.saturating_sub(lower_checks);
                    for delta in 1..=remaining_checks as u64 {
                        if qo.amount_in <= N::from(delta) {
                            break;
                        }
                        let candidate = &qo.amount_in - delta;
                        let candidate_out = try_underlying_ref(
                            &mb, &mab, &mr, &ma, &mf, &mad, &base, &candidate, i, j,
                        )
                        .map(|value| value.amount_out)
                        .unwrap_or_else(|_| N::zero());
                        if candidate_out >= q.amount_out {
                            lower_hits += 1;
                        }
                        lower_checks += 1;
                    }
                    if qo.amount_in == expected_input {
                        assert_eq!(lower_hits, 0);
                    }
                    if qo.amount_in != expected_input {
                        let proof = two_crossing_proof(
                            &q.amount_out,
                            &qo.amount_in,
                            &expected_input,
                            |candidate| {
                                try_underlying_ref(
                                    &mb, &mab, &mr, &ma, &mf, &mad, &base, candidate, i, j,
                                )
                                .map(|value| value.amount_out)
                                .unwrap_or_else(|_| N::zero())
                            },
                        );
                        eprintln!(
                            "underlying non-monotonic pair=({i},{j}) target={} x={} e={} out_x={} out_x_prev={} out_e={} out_e_prev={}",
                            q.amount_out, qo.amount_in, expected_input, proof.0, proof.1, proof.2, proof.3
                        );
                        non_monotonic += 1;
                    }
                    assert!(qo.amount_out >= q.amount_out);
                    let replay = try_underlying_ref(
                        &mb,
                        &mab,
                        &mr,
                        &ma,
                        &mf,
                        &mad,
                        &base,
                        &qo.amount_in,
                        i,
                        j,
                    )
                    .unwrap_or_else(|error| {
                        panic!("reference rejected production exact-out input: {error}")
                    });
                    assert_underlying(&qo, &replay);
                    out_ok += 1;
                }
                Err(error) => {
                    assert_eq!(error.0, "CURVE_EXACT_OUT_UNREACHABLE");
                    assert!(expected_input <= input);
                    prove_unreachable_after_search(&q.amount_out, &expected_input, |candidate| {
                        try_underlying_ref(&mb, &mab, &mr, &ma, &mf, &mad, &base, candidate, i, j)
                            .map(|value| value.amount_out)
                            .unwrap_or_else(|_| N::zero())
                    });
                    unreachable += 1;
                }
            }
        }
    }
    assert!(
        in_ok >= 200 && out_ok >= 200,
        "underlying samples in={in_ok} out={out_ok}"
    );
    eprintln!("underlying pair_counts={pair_counts:?} rejected_states={rejected_states}");
    assert!(pairs.iter().all(|(i, j)| pair_counts[*i][*j] >= 20));
    assert!(
        lower_checks >= 200,
        "underlying lower-input checks={lower_checks}"
    );
    assert!(non_monotonic <= out_ok / 10 + 1);
    assert!(unreachable <= out_ok / 10 + 1);
    eprintln!("meta underlying exact_in={in_ok} exact_out={out_ok} non_monotonic={non_monotonic} unreachable={unreachable}");
}

#[test]
fn meta_underlying_continuous_random_groups_compare_complete_state() {
    let mut rng = Rng(0x6d6574615f636f6e);
    let mut groups = 0usize;
    let mut trades = 0usize;
    for _ in 0..100 {
        let base_amp = N::from(1_000u64 + rng.next() % 200_000);
        let mut base_rates = Vec::with_capacity(3);
        let mut base_balances = Vec::with_capacity(3);
        for _ in 0..3 {
            let rate = {
                let decimals = rng.decimals();
                rng.rate(decimals)
            };
            base_balances.push(rng.target_xp() * P / &rate);
            base_rates.push(rate);
        }
        let base_d = invariant_extended(&norm(&base_balances, &base_rates), &base_amp, false)
            .unwrap_or_else(|error| panic!("continuous base reference did not converge: {error}"));
        let base_admin_balances: Vec<N> = base_balances
            .iter()
            .map(|balance| rng.admin_balance(balance))
            .collect();
        let base_fee = rng.fee();
        let base_admin_fee = rng.admin_fee();
        let base_vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let mut base = curve_multi::BaseLiquidityState {
            balances: base_balances,
            admin_balances: base_admin_balances,
            rates: base_rates,
            amplification: base_amp,
            fee: base_fee,
            admin_fee: base_admin_fee,
            total_supply: &base_d * P / base_vp,
        };
        let meta_rate = {
            let decimals = rng.decimals();
            rng.rate(decimals)
        };
        let meta_vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
        let mut mb = vec![
            rng.target_xp() * P / &meta_rate,
            rng.target_xp() * P / &meta_vp,
        ];
        let mut mab: Vec<N> = mb
            .iter()
            .map(|balance| rng.admin_balance(balance))
            .collect();
        let mr = vec![meta_rate, meta_vp];
        let ma = N::from(1_000u64 + rng.next() % 200_000);
        let mf = rng.fee();
        let mad = rng.admin_fee();
        let mut successful = 0usize;
        for _ in 0..(4 + (rng.next() % 3) as usize) {
            let i = (rng.next() % 4) as usize;
            let mut j = (rng.next() % 4) as usize;
            if i == j {
                j = (j + 1) % 4;
            }
            let input = if i == 0 {
                (&mb[0] / 100u64).max(N::one())
            } else {
                (&base.balances[i - 1] / 100u64).max(N::one())
            };
            let production = curve_multi::quote_meta_underlying_exact_in(
                &mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j,
            );
            let reference = try_underlying_ref(&mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j);
            match (reference, production) {
                (Ok(expected), Ok(actual)) => {
                    assert_underlying(&actual, &expected);
                    mb = actual.next_meta_balances.clone();
                    mab = actual.next_meta_admin_balances.clone();
                    base.balances = actual.next_base_balances.clone();
                    base.admin_balances = actual.next_base_admin_balances.clone();
                    base.total_supply = actual.next_base_total_supply.clone();
                    successful += 1;
                    trades += 1;
                }
                (Err(expected), Err(actual)) => assert_eq!(actual.0, expected),
                (Err(expected), Ok(_)) => {
                    panic!("continuous underlying reference rejected while production succeeded: {expected}")
                }
                (Ok(_), Err(actual)) => {
                    panic!(
                        "continuous underlying production rejected reference success: {actual:?}"
                    )
                }
            }
        }
        assert!(
            successful >= 3,
            "continuous underlying group had {successful} successes"
        );
        groups += 1;
    }
    assert_eq!(groups, 100);
    eprintln!("meta underlying continuous groups={groups} trades={trades}");
}

#[test]
fn meta_underlying_small_log_amounts_compare_success_and_dust() {
    let mut rng = Rng(0x756e6465725f736d);
    let mut success = [0usize; 2];
    let mut dust = [0usize; 2];
    let mut rejected_states = 0usize;
    for direction in 0..2 {
        for _ in 0..100 {
            let base_amp = N::from(10_000u64);
            let mut base_rates = Vec::with_capacity(3);
            let mut base_balances = Vec::with_capacity(3);
            for _ in 0..3 {
                let decimals = rng.decimals();
                let rate = rng.rate(decimals);
                base_balances.push(N::from(10u64).pow(24) * P / &rate);
                base_rates.push(rate);
            }
            let base_d =
                match invariant_extended(&norm(&base_balances, &base_rates), &base_amp, false) {
                    Ok(value) => value,
                    Err(reference_error) => {
                        let production = curve_multi::quote_base_add_liquidity_one_coin(
                            &base_balances,
                            &vec![N::zero(); 3],
                            &base_rates,
                            &base_amp,
                            &N::zero(),
                            &N::zero(),
                            &N::from(10u64).pow(24),
                            &N::one(),
                            0,
                        );
                        match production {
                            Err(error) => assert_eq!(error.0, reference_error),
                            Ok(_) => panic!(
                                "small underlying reference D rejected while production accepted"
                            ),
                        }
                        rejected_states += 1;
                        continue;
                    }
                };
            let base_fee = rng.fee();
            let base_admin_fee = rng.admin_fee();
            let base = curve_multi::BaseLiquidityState {
                balances: base_balances,
                admin_balances: vec![N::zero(); 3],
                rates: base_rates,
                amplification: base_amp,
                fee: base_fee,
                admin_fee: base_admin_fee,
                total_supply: &base_d * P / (N::from(P) + N::from(rng.next() % (P / 2 + 1))),
            };
            let meta_rate = {
                let decimals = rng.decimals();
                rng.rate(decimals)
            };
            let meta_vp = N::from(P) + N::from(rng.next() % (P / 2 + 1));
            let mb = vec![
                rng.target_xp() * P / &meta_rate,
                rng.target_xp() * P / &meta_vp,
            ];
            let mab = mb
                .iter()
                .map(|balance| rng.admin_balance(balance))
                .collect::<Vec<_>>();
            let mr = vec![meta_rate, meta_vp];
            let ma = N::from(10_000u64);
            let mf = rng.fee();
            let mad = rng.admin_fee();
            let (i, j, reserve) = if direction == 0 {
                (0usize, 1usize, mb[0].clone())
            } else {
                (1usize, 0usize, base.balances[0].clone())
            };
            let exponent = if success[direction] + dust[direction] < 50 {
                0
            } else {
                rng.next() % reserve.bits().max(1)
            };
            let input = (N::one() << exponent as usize).min(reserve.clone());
            let production = curve_multi::quote_meta_underlying_exact_in(
                &mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j,
            );
            let reference = try_underlying_ref(&mb, &mab, &mr, &ma, &mf, &mad, &base, &input, i, j);
            match (reference, production) {
                (Ok(expected), Ok(actual)) => {
                    assert_underlying(&actual, &expected);
                    success[direction] += 1;
                }
                (Err(expected), Err(actual)) => {
                    assert_eq!(actual.0, expected);
                    if actual.0 == "CURVE_INPUT_DUST" {
                        dust[direction] += 1;
                    }
                }
                (Err(expected), Ok(_)) => panic!("small underlying reference rejected {expected}"),
                (Ok(_), Err(actual)) => panic!("small underlying production rejected {actual:?}"),
            }
        }
    }
    assert!(success.iter().all(|count| *count > 0));
    assert!(dust.iter().all(|count| *count > 0));
    eprintln!(
        "underlying small amounts success={success:?} dust={dust:?} rejected_states={rejected_states}"
    );
}

fn state_from(v: &Value) -> curve_ng::NgOracleState {
    curve_ng::NgOracleState {
        stored_balances: ns(&v["stored_balances"]),
        live_balances: Vec::new(),
        stlink_shares: None,
        admin_balances: ns(&v["admin_balances"]),
        last_prices_packed: ns(&v["last_prices_packed"]),
        last_d_packed: n(&v["last_d_packed"]),
        ma_last_time: n(&v["ma_last_time"]),
        ma_exp_time: v["ma_exp_time"]
            .as_u64()
            .unwrap_or_else(|| n(&v["ma_exp_time"]).to_u64().unwrap()),
        d_ma_time: v["d_ma_time"]
            .as_u64()
            .unwrap_or_else(|| n(&v["d_ma_time"]).to_u64().unwrap()),
        timestamp: v["timestamp"].as_u64().unwrap(),
    }
}

#[test]
fn ng_fixture_full_state_and_rate_corpus() {
    let d: Value =
        serde_json::from_str(include_str!("../../../test/contracts/curve-ng-state.json")).unwrap();
    let mut successful = 0;
    for s in d["scenarios"].as_array().unwrap() {
        for row in s["steps"].as_array().unwrap() {
            let state = state_from(&row["state"]);
            let q = curve_ng::quote_full_exact_in(
                &ns(&row["balances"]),
                &n(&row["amp"]),
                &ns(&row["rates"]),
                &n(&row["fee"]),
                &n(&row["admin_fee"]),
                &n(&row["offpeg_fee_multiplier"]),
                &n(&row["input"]),
                row["index_in"].as_u64().unwrap() as usize,
                row["index_out"].as_u64().unwrap() as usize,
                &state,
            );
            if row["expected"]["reverted"] == true {
                match q {
                    Err(error) => assert!(!error.0.is_empty()),
                    Ok(_) => panic!("fixture expected NG revert but production succeeded"),
                }
            } else {
                let q = q.unwrap();
                assert_eq!(q.amount_out, n(&row["expected"]["amount_out"]));
                assert_eq!(q.next_balances, ns(&row["expected"]["next_balances"]));
                assert_eq!(q.next_state, state_from(&row["expected"]["next_state"]));
                successful += 1;
            }
        }
    }
    assert!(successful >= 100);
    eprintln!("NG fixture full-state successful={successful}");
    let cases = d["exp_cases"].as_array().unwrap();
    assert_eq!(cases.len(), 44);
    for row in cases {
        let x: BigInt = row["x"].as_str().unwrap().parse().unwrap();
        let got = curve_ng::wad_exp(&x);
        if row["reverted"] == true {
            match got {
                Err(error) => assert!(matches!(
                    error.0.as_str(),
                    "CURVE_NG_INT256_OVERFLOW"
                        | "CURVE_NG_WAD_EXP_OVERFLOW"
                        | "CURVE_NG_EXP_SHIFT_CONVERSION"
                )),
                Ok(_) => panic!("fixture expected wad_exp revert but production succeeded"),
            }
        } else {
            assert_eq!(got.unwrap(), n(&row["expected"]));
        }
    }
}

#[test]
fn ng_wad_exp_random_high_precision_series() {
    let mut rng = Rng(0x7761645f65787072);
    let lower = BigInt::from(-41_446_531_673_892_822_313i128);
    let upper = BigInt::from(135_305_999_368_893_231_589i128);
    let mut cases = vec![
        BigInt::zero(),
        lower.clone() - 1,
        lower.clone(),
        lower.clone() + 1,
        upper.clone() - 1,
        upper.clone(),
        upper.clone() + 1,
    ];
    for _ in 0..993 {
        let span = 180_000_000_000_000_000_000u128;
        let value = (rng.next() as u128 % span) as i128 - 45_000_000_000_000_000_000i128;
        cases.push(BigInt::from(value));
    }
    assert_eq!(cases.len(), 1000);
    for x in cases {
        let got = curve_ng::wad_exp(&x);
        if x <= lower {
            assert_eq!(got.unwrap(), N::zero());
        } else if x >= upper {
            assert!(got.is_err());
        } else if x < &upper - BigInt::from(1_000_000_000_000_000_000u64) {
            let expected = wad_exp_series_ref(&x);
            let actual = got.unwrap();
            assert!(
                abs_diff(&actual, &expected) <= N::from(2u8),
                "wad_exp series mismatch x={x} actual={actual} expected={expected}"
            );
        } else {
            assert!(got.is_ok());
        }
    }
    eprintln!("NG wad_exp high-precision random cases=1000");
}

#[test]
fn ng_random_dynamic_fee_rates_and_exact_quotes() {
    let mut rng = Rng(0x6e675f72616e646f);
    let mut ok = 0usize;
    let mut unreachable = 0usize;
    let mut non_monotonic = 0usize;
    let mut lower_checks = 0usize;
    let mut multiplier_counts = [0usize; 3];
    let mut amount_classes = [0usize; 4];
    let mut oracle_dt_counts = [0usize; 4];
    let mut capped_spots = 0usize;
    for k in 0..600 {
        if ok >= 200
            && multiplier_counts.iter().all(|count| *count >= 50)
            && amount_classes.iter().all(|count| *count >= 50)
        {
            break;
        }
        let mut rates = Vec::with_capacity(3);
        let mut b = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            let target = rng.target_xp();
            b.push(target * P / &rate);
            rates.push(rate);
        }
        let amp = rng.amp();
        let fee = N::zero();
        let admin = N::zero();
        let multiplier_index = (k % 3) as usize;
        multiplier_counts[multiplier_index] += 1;
        let mult = match multiplier_index {
            0 => N::from(FD),
            1 => N::from(FD) + N::from(1 + rng.next() % (4 * FD)),
            _ => N::from(5 * FD) + N::from(rng.next() % (25 * FD + 1)),
        };
        let fee = fee.min(N::from(5_000_000_000u64) * N::from(FD) / &mult);
        let xi = N::from(1u64) + N::from(rng.next() % 1_000_000);
        let xj = N::from(1u64) + N::from(rng.next() % 1_000_000);
        assert_eq!(
            curve_ng::dynamic_fee(&xi, &xj, &fee, &mult).unwrap(),
            dynamic_fee_ref(&xi, &xj, &fee, &mult)
        );
        let i = (rng.next() % 3) as usize;
        let j = (i + 1 + (rng.next() % 2) as usize) % 3;
        let amount_class = k % 4;
        let input = rng.amount_class(&b[i], amount_class);
        amount_classes[amount_class] += 1;
        let rf = reference::ng_quote(&b, &amp, &rates, &fee, &admin, &mult, &input, i, j);
        assert!(!rf.out.is_zero(), "random NG generator produced dust");
        let admin_balances: Vec<N> = b.iter().map(|balance| rng.admin_balance(balance)).collect();
        let stored_balances: Vec<N> = b.iter().zip(&admin_balances).map(|(x, a)| x + a).collect();
        let timestamp = 10_000_000u64 + rng.next() % 1_000_000;
        let dt_class = k % 4;
        oracle_dt_counts[dt_class] += 1;
        let dt = match dt_class {
            0 => 0,
            1 => 1 + rng.next() % 5,
            2 => 3_600 + rng.next() % 3_600,
            _ => 10 * 86_400 + rng.next() % 86_400,
        };
        let price_time = timestamp - dt;
        let d_time = timestamp
            - match dt_class {
                0 => 0,
                1 => 1 + rng.next() % 5,
                2 => 3_600 + rng.next() % 3_600,
                _ => 10 * 86_400 + rng.next() % 86_400,
            };
        let mut spot_seed = Vec::with_capacity(2);
        for _ in 0..2 {
            let spot = if k % 8 == 0 {
                capped_spots += 1;
                N::from(2 * P)
            } else {
                N::from(rng.next() % (2 * P + 1))
            };
            spot_seed.push(spot);
        }
        let state = curve_ng::NgOracleState {
            stored_balances,
            live_balances: Vec::new(),
            stlink_shares: None,
            admin_balances,
            last_prices_packed: spot_seed
                .into_iter()
                .map(|spot| pack_ref(&spot, &N::from(rng.next() % (2 * P + 1))))
                .collect(),
            last_d_packed: pack_ref(
                &(&N::from(rng.next()) * N::from(10u8).pow(18)),
                &N::from(rng.next() % P),
            ),
            ma_last_time: pack_ref(&N::from(price_time), &N::from(d_time)),
            ma_exp_time: 1 + rng.next() % (3 * 86_400),
            d_ma_time: 1 + rng.next() % (3 * 86_400),
            timestamp,
        };
        let q = curve_ng::quote_full_exact_in(
            &b, &amp, &rates, &fee, &admin, &mult, &input, i, j, &state,
        )
        .unwrap();
        assert_eq!(q.amount_out, rf.out);
        assert_eq!(q.next_balances, rf.next);
        assert_eq!(q.admin_fee_amount, rf.admin_raw);
        assert_eq!(q.fee_rate, rf.fee_rate);
        assert_eq!(
            q.next_state,
            ng_next_state_ref(&state, &b, &rates, &amp, &input, i, j, &rf)
        );
        match curve_ng::quote_full_exact_out(
            &b, &amp, &rates, &fee, &admin, &mult, &rf.out, i, j, &state,
        ) {
            Ok(qo) => {
                assert_eq!(qo.amount_out, rf.out);
                let expected_input = minimum_input_bounded(&rf.out, &input, |candidate| {
                    reference::ng_quote(&b, &amp, &rates, &fee, &admin, &mult, candidate, i, j).out
                });
                if lower_checks < 200 && qo.amount_in > N::one() {
                    let previous = &qo.amount_in - 1u8;
                    let below = curve_ng::quote_full_exact_in(
                        &b, &amp, &rates, &fee, &admin, &mult, &previous, i, j, &state,
                    );
                    match below {
                        Ok(value) => assert!(value.amount_out < rf.out),
                        Err(error) => assert_eq!(error.0, "CURVE_INPUT_DUST"),
                    }
                    lower_checks += 1;
                }
                if qo.amount_in != expected_input {
                    let proof =
                        two_crossing_proof(&rf.out, &qo.amount_in, &expected_input, |candidate| {
                            reference::ng_quote(
                                &b, &amp, &rates, &fee, &admin, &mult, candidate, i, j,
                            )
                            .out
                        });
                    eprintln!(
                        "NG non-monotonic target={} x={} e={} out_x={} out_x_prev={} out_e={} out_e_prev={}",
                        rf.out, qo.amount_in, expected_input, proof.0, proof.1, proof.2, proof.3
                    );
                    non_monotonic += 1;
                }
                let replay = curve_ng::quote_full_exact_in(
                    &b,
                    &amp,
                    &rates,
                    &fee,
                    &admin,
                    &mult,
                    &qo.amount_in,
                    i,
                    j,
                    &state,
                )
                .unwrap();
                assert_eq!(replay.amount_in, qo.amount_in);
                assert_eq!(replay.amount_out, qo.amount_out);
                assert_eq!(replay.next_balances, qo.next_balances);
                assert_eq!(replay.admin_fee_amount, qo.admin_fee_amount);
                assert_eq!(replay.fee_rate, qo.fee_rate);
                assert_eq!(replay.invariant, qo.invariant);
                assert_eq!(replay.next_state, qo.next_state);
                ok += 1;
            }
            Err(error) => {
                assert_eq!(error.0, "CURVE_EXACT_OUT_UNREACHABLE");
                // The independent input quote is reachable, so this is a
                // documented integer-rounding/non-monotonic witness for the
                // production exact-out binary search.  Count it explicitly
                // instead of hiding a one-sided error.
                let expected_input = minimum_input_bounded(&rf.out, &input, |candidate| {
                    reference::ng_quote(&b, &amp, &rates, &fee, &admin, &mult, candidate, i, j).out
                });
                assert!(expected_input <= input);
                prove_unreachable_after_search(&rf.out, &expected_input, |candidate| {
                    reference::ng_quote(&b, &amp, &rates, &fee, &admin, &mult, candidate, i, j).out
                });
                unreachable += 1;
            }
        }
    }
    assert!(ok >= 200, "NG successful samples={ok}");
    assert!(multiplier_counts.iter().all(|count| *count >= 50));
    assert!(amount_classes.iter().all(|count| *count >= 50));
    assert!(oracle_dt_counts.iter().all(|count| *count >= 50));
    assert!(capped_spots >= 30);
    assert!(lower_checks >= 200, "NG lower-input checks={lower_checks}");
    assert!(non_monotonic <= ok / 10 + 1);
    assert!(unreachable <= ok / 10 + 1);
    eprintln!("NG random exact_in/exact_out={ok} non_monotonic={non_monotonic} unreachable={unreachable} dynamic-fee counts={multiplier_counts:?} amount_classes={amount_classes:?} oracle_dt={oracle_dt_counts:?} capped_spots={capped_spots}");
}

#[test]
fn ng_exact_out_non_monotonic_known_repro() {
    let balances = vec![
        big("4605263157894736842"),
        big("5937500000000000000"),
        big("816666666666666666666"),
    ];
    let amp = big("790000");
    let rates = vec![
        big("190000000000000000000000"),
        big("16000000000000000000000"),
        big("120000000000000000000"),
    ];
    let fee = big("425089489");
    let admin = big("4092921239");
    let multiplier = big("117622291878");
    let input = big("4605263157894736843");
    let output = big("652821275167911447032");
    let state = curve_ng::NgOracleState {
        stored_balances: vec![
            big("4765065789473684210"),
            big("6071093750000000000"),
            big("843943333333333333332"),
        ],
        live_balances: Vec::new(),
        stlink_shares: None,
        admin_balances: vec![
            big("159802631578947368"),
            big("133593750000000000"),
            big("27276666666666666666"),
        ],
        last_prices_packed: vec![
            big("416831208668281652379326424154815012230165892144340227412"),
            big("150526721156650696940732048035858763268147233613108891425"),
        ],
        last_d_packed: big("228487192461218811577149897971398007905372995064829575168"),
        ma_last_time: big("3211840871339741763891854002645817069426139152"),
        ma_exp_time: 48_932,
        d_ma_time: 67_325,
        timestamp: 10_339_590,
    };
    let exact_in = curve_ng::quote_full_exact_in(
        &balances,
        &amp,
        &rates,
        &fee,
        &admin,
        &multiplier,
        &input,
        0,
        2,
        &state,
    )
    .unwrap();
    assert_eq!(exact_in.amount_out, output);
    // Integer output rounding can skip the exact target. The public exact-out
    // API rejects this conservative case instead of over-quoting it.
    let exact_out = curve_ng::quote_full_exact_out(
        &balances,
        &amp,
        &rates,
        &fee,
        &admin,
        &multiplier,
        &output,
        0,
        2,
        &state,
    )
    .unwrap_err();
    assert_eq!(exact_out.0, "CURVE_EXACT_OUT_UNREACHABLE");
}

#[test]
fn ng_live_balances_random_full_state() {
    let mut rng = Rng(0x6e675f6c69766573);
    let mut successes = 0usize;
    for _ in 0..60 {
        let mut rates = Vec::with_capacity(3);
        let mut balances = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            balances.push(rng.target_xp() * P / &rate);
            rates.push(rate);
        }
        let amp = N::from(1_000u64 + rng.next() % 200_000);
        let admin_fee = rng.admin_fee();
        let admin_balances: Vec<N> = balances.iter().map(|b| rng.admin_balance(b)).collect();
        let live_balances: Vec<N> = balances
            .iter()
            .zip(&admin_balances)
            .map(|(b, a)| b + a)
            .collect();
        let mut stored_balances = live_balances.clone();
        for (index, stored) in stored_balances.iter_mut().enumerate() {
            let delta = (&live_balances[index] / 20u8).max(N::one());
            if index % 2 == 0 {
                *stored += &delta;
            } else {
                *stored -= &delta;
            }
        }
        let timestamp = 10_000_000 + rng.next() % 1_000_000;
        let state = curve_ng::NgOracleState {
            stored_balances,
            live_balances: live_balances.clone(),
            stlink_shares: None,
            admin_balances: admin_balances.clone(),
            last_prices_packed: (0..2)
                .map(|_| pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)))
                .collect(),
            last_d_packed: pack_ref(
                &(&N::from(rng.next()) * N::from(10u8).pow(18)),
                &N::from(rng.next() % P),
            ),
            ma_last_time: pack_ref(
                &N::from(timestamp - rng.next() % 100_000),
                &N::from(timestamp - rng.next() % 100_000),
            ),
            ma_exp_time: 1 + rng.next() % (3 * 86_400),
            d_ma_time: 1 + rng.next() % (3 * 86_400),
            timestamp,
        };
        let fee = rng.fee();
        let multiplier = N::from(FD) + N::from(1 + rng.next() % (20 * FD));
        let fee = fee.min(N::from(5_000_000_000u64) * N::from(FD) / &multiplier);
        let i = (rng.next() % 3) as usize;
        let j = (i + 1 + (rng.next() % 2) as usize) % 3;
        let input = (&balances[i] / 1000u64).max(N::one());
        let reference = reference::ng_quote(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin_fee,
            &multiplier,
            &input,
            i,
            j,
        );
        assert!(!reference.out.is_zero());
        let actual = curve_ng::quote_full_exact_in(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin_fee,
            &multiplier,
            &input,
            i,
            j,
            &state,
        )
        .unwrap();
        assert_eq!(actual.amount_out, reference.out);
        assert_eq!(actual.next_balances, reference.next);
        let mut expected = state.clone();
        expected.stored_balances[i] += &input;
        expected.stored_balances[j] = &live_balances[j] - &reference.out;
        expected.live_balances[i] += &input;
        expected.live_balances[j] -= &reference.out;
        expected.admin_balances[j] += &reference.admin_raw;
        let xp0 = norm(&balances, &rates);
        let d = reference::invariant(&xp0, &amp, true);
        let x = &xp0[i] + &input * &rates[i] / P;
        let y = reference::solve_y(i, j, &x, &xp0, &amp, &d);
        let mut xp = xp0;
        xp[i] = x;
        xp[j] = y;
        oracle_update_ref(&xp, &amp, &d, &mut expected);
        assert_eq!(actual.next_state, expected);
        successes += 1;
    }
    assert_eq!(successes, 60);
    eprintln!("NG live_balances full-state samples={successes}");
}

#[test]
fn ng_coin_count_profiles_random_full_state() {
    let mut rng = Rng(0x6e675f636f696e73);
    let mut samples = [0usize; 9];
    for n_coins in 2..=8 {
        for _ in 0..5 {
            let mut balances = Vec::with_capacity(n_coins);
            let mut rates = Vec::with_capacity(n_coins);
            for _ in 0..n_coins {
                let decimals = rng.decimals();
                let rate = rng.rate(decimals);
                balances.push(rng.target_xp() * P / &rate);
                rates.push(rate);
            }
            let amp = N::from(1_000u64 + rng.next() % 200_000);
            let fee = N::from(rng.next() % 5_000_001u64);
            let admin_fee = rng.admin_fee();
            let multiplier = N::from(FD);
            let admins = vec![N::zero(); n_coins];
            let timestamp = 10_000_000 + rng.next() % 1_000_000;
            let state = curve_ng::NgOracleState {
                stored_balances: balances.clone(),
                live_balances: Vec::new(),
                stlink_shares: None,
                admin_balances: admins,
                last_prices_packed: (0..n_coins - 1)
                    .map(|_| pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)))
                    .collect(),
                last_d_packed: pack_ref(&N::from(rng.next()), &N::from(rng.next() % P)),
                ma_last_time: pack_ref(
                    &N::from(timestamp - rng.next() % 100_000),
                    &N::from(timestamp - rng.next() % 100_000),
                ),
                ma_exp_time: 1 + rng.next() % (3 * 86_400),
                d_ma_time: 1 + rng.next() % (3 * 86_400),
                timestamp,
            };
            let i = (rng.next() % n_coins as u64) as usize;
            let mut j = (rng.next() % n_coins as u64) as usize;
            if i == j {
                j = (j + 1) % n_coins;
            }
            let input = (&balances[i] / 1000u64).max(N::one());
            let rf = reference::ng_quote(
                &balances,
                &amp,
                &rates,
                &fee,
                &admin_fee,
                &multiplier,
                &input,
                i,
                j,
            );
            assert!(!rf.out.is_zero());
            let q = curve_ng::quote_full_exact_in(
                &balances,
                &amp,
                &rates,
                &fee,
                &admin_fee,
                &multiplier,
                &input,
                i,
                j,
                &state,
            )
            .unwrap();
            assert_eq!(q.amount_out, rf.out);
            assert_eq!(q.next_balances, rf.next);
            assert_eq!(
                q.next_state,
                ng_next_state_ref(&state, &balances, &rates, &amp, &input, i, j, &rf)
            );
            samples[n_coins] += 1;
        }
    }
    assert!(samples[2..=8].iter().all(|count| *count >= 5));
    eprintln!("NG coin-count profile samples={samples:?}");
}

#[test]
fn ng_stlink_shares_random_full_state() {
    use xone_domain::{curve_ng_state::StlinkShares, Amount};

    let mut rng = Rng(0x6e675f73746c696e);
    let mut successes = 0usize;
    for _ in 0..30 {
        let mut rates = Vec::with_capacity(3);
        let mut balances = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            balances.push(rng.target_xp() * P / &rate);
            rates.push(rate);
        }
        let amp = N::from(1_000u64 + rng.next() % 200_000);
        let admin_fee = rng.admin_fee();
        let admin_balances: Vec<N> = balances.iter().map(|b| rng.admin_balance(b)).collect();
        let live_balances: Vec<N> = balances
            .iter()
            .zip(&admin_balances)
            .map(|(b, a)| b + a)
            .collect();
        let total_shares = N::from(P);
        let pool_shares = &total_shares / 2u8;
        let total_staked = &live_balances[0] * 2u8;
        let shares = StlinkShares {
            token_index: 0,
            pool_shares: Amount(pool_shares.clone()),
            total_shares: Amount(total_shares.clone()),
            total_staked: Amount(total_staked.clone()),
        };
        let timestamp = 10_000_000 + rng.next() % 1_000_000;
        let mut stored_balances = live_balances.clone();
        for (index, stored) in stored_balances.iter_mut().enumerate() {
            let delta = (&live_balances[index] / 20u8).max(N::one());
            if index % 2 == 0 {
                *stored += &delta;
            } else {
                *stored -= &delta;
            }
        }
        let state = curve_ng::NgOracleState {
            stored_balances,
            live_balances: live_balances.clone(),
            stlink_shares: Some(shares),
            admin_balances: admin_balances.clone(),
            last_prices_packed: (0..2)
                .map(|_| pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)))
                .collect(),
            last_d_packed: pack_ref(&N::from(rng.next()), &N::from(rng.next() % P)),
            ma_last_time: pack_ref(
                &N::from(timestamp - rng.next() % 100_000),
                &N::from(timestamp - rng.next() % 100_000),
            ),
            ma_exp_time: 1 + rng.next() % (3 * 86_400),
            d_ma_time: 1 + rng.next() % (3 * 86_400),
            timestamp,
        };
        let multiplier = N::from(FD) + N::from(1 + rng.next() % (20 * FD));
        let fee = rng
            .fee()
            .min(N::from(5_000_000_000u64) * N::from(FD) / &multiplier);
        let input = (&balances[0] / 1000u64).max(N::one());
        let transferred = &input * &total_shares / &total_staked;
        let next_pool_shares = &pool_shares + &transferred;
        let credited = &next_pool_shares * &total_staked / &total_shares - &live_balances[0];
        assert!(!credited.is_zero());
        let reference = reference::ng_quote(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin_fee,
            &multiplier,
            &credited,
            0,
            1,
        );
        assert!(!reference.out.is_zero());
        let actual = curve_ng::quote_full_exact_in(
            &balances,
            &amp,
            &rates,
            &fee,
            &admin_fee,
            &multiplier,
            &input,
            0,
            1,
            &state,
        )
        .unwrap();
        assert_eq!(actual.amount_in, input);
        assert_eq!(actual.amount_out, reference.out);
        assert_eq!(actual.next_balances, reference.next);
        let mut expected = state.clone();
        expected.stored_balances[0] += &credited;
        expected.stored_balances[1] = &live_balances[1] - &reference.out;
        expected.live_balances[0] += &credited;
        expected.live_balances[1] -= &reference.out;
        expected.admin_balances[1] += &reference.admin_raw;
        expected.stlink_shares.as_mut().unwrap().pool_shares = Amount(next_pool_shares);
        let xp0 = norm(&balances, &rates);
        let d = reference::invariant(&xp0, &amp, true);
        let x = &xp0[0] + &credited * &rates[0] / P;
        let y = reference::solve_y(0, 1, &x, &xp0, &amp, &d);
        let mut xp = xp0;
        xp[0] = x;
        xp[1] = y;
        oracle_update_ref(&xp, &amp, &d, &mut expected);
        assert_eq!(actual.next_state, expected);
        successes += 1;
    }
    assert_eq!(successes, 30);
    eprintln!("NG stlink full-state samples={successes}");
}

#[test]
fn ng_stored_rates_all_snapshot_kinds_and_time_boundaries() {
    use curve_ng::{stored_rates, RateSnapshot};
    let mut rng = Rng(0x73746f7265647261);
    for k in 0..60 {
        let m = vec![rng.target_xp(), rng.target_xp(), rng.target_xp()];
        let oracle = N::from(P + (k as u64) * 1_000_000);
        let conv = N::from(1_000_000u64 + rng.next() % 1_000_000);
        let scale = N::from(P / 2 + rng.next() % (P + 1));
        let snapshots = vec![
            RateSnapshot::Standard,
            RateSnapshot::Oracle {
                fetched_rate: oracle.clone(),
            },
            RateSnapshot::Erc4626 {
                converted_assets: conv.clone(),
                scale_factor: scale.clone(),
            },
        ];
        let got = stored_rates(&m, &snapshots).unwrap();
        assert_eq!(got[0], m[0]);
        assert_eq!(got[1], &m[1] * &oracle / P);
        assert_eq!(got[2], &m[2] * &conv * &scale / P);
    }
    eprintln!("NG stored-rate snapshot cases=180");
    let m = vec![N::from(P), N::from(P), N::from(P)];
    match stored_rates(&m, &[RateSnapshot::Standard]) {
        Err(error) => assert_eq!(error.0, "CURVE_NG_INVALID_RATE_SHAPE"),
        Ok(_) => panic!("stored_rates accepted a mismatched snapshot shape"),
    }
}

#[test]
fn meta_ng_rejection_codes_are_exact_for_single_field_mutations() {
    for count in [2usize, 4usize] {
        let balances = vec![N::from(10u64).pow(24); count];
        let rates = vec![N::from(P); count];
        let error = curve_multi::quote_base_add_liquidity_one_coin(
            &balances,
            &vec![N::zero(); count],
            &rates,
            &N::from(12_300u64),
            &N::zero(),
            &N::zero(),
            &N::from(10u64).pow(24),
            &N::one(),
            0,
        )
        .unwrap_err();
        assert_eq!(error.0, "CURVE_BASE_INVALID_SHAPE");
    }
    let mut rng = Rng(0x72656a656374696f);
    let mut distinct = std::collections::HashSet::new();
    for k in 0..10 {
        let mut b3 = Vec::with_capacity(3);
        let mut rates3 = Vec::with_capacity(3);
        for _ in 0..3 {
            let decimals = rng.decimals();
            let rate = rng.rate(decimals);
            rates3.push(rate.clone());
            b3.push(rng.target_xp() * P / rate);
        }
        distinct.insert(format!("{b3:?}{rates3:?}"));
        let admins = vec![N::zero(); 3];
        let timestamp = 10_000 + k as u64 * 101;
        let state = curve_ng::NgOracleState {
            stored_balances: b3.clone(),
            live_balances: Vec::new(),
            stlink_shares: None,
            admin_balances: admins.clone(),
            last_prices_packed: vec![
                pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)),
                pack_ref(&N::from(rng.next() % (2 * P + 1)), &N::from(rng.next() % P)),
            ],
            last_d_packed: pack_ref(&N::from(rng.next()), &N::from(rng.next() % P)),
            ma_last_time: pack_ref(&N::from(timestamp - 1), &N::from(timestamp - 2)),
            ma_exp_time: 1 + rng.next() % (3 * 86_400),
            d_ma_time: 1 + rng.next() % (3 * 86_400),
            timestamp,
        };
        let error = curve_multi::quote_meta_exact_in(
            &vec![N::from(k + 1), N::from(k + 2), N::from(k + 3)],
            &N::from(12_300u64 + k as u64),
            &N::from(P + k as u64),
            &N::from(P + 2 * k as u64),
            &N::from(k as u64),
            &N::from(k as u64),
            &N::one(),
            0,
            1,
        )
        .unwrap_err();
        assert_eq!(error.0, "CURVE_META_INVALID_COIN_COUNT");
        let error = curve_multi::meta_underlying_boundary(4 + k, 0).unwrap_err();
        assert_eq!(error.0, "CURVE_META_INVALID_UNDERLYING_INDEX");
        let error = curve_multi::quote_base_remove_liquidity_one_coin(
            &b3,
            &admins,
            &rates3,
            &N::from(12_300u64 + k as u64),
            &N::from(k as u64),
            &N::from(k as u64),
            &(&N::from(10u64).pow(24) + k as u64),
            &(&N::from(10u64).pow(24) + k as u64),
            k % 3,
        )
        .unwrap_err();
        assert_eq!(error.0, "CURVE_BASE_INVALID_BURN");
        let error = curve_ng::quote_full_exact_in(
            &b3,
            &N::from(12_300u64 + k as u64),
            &rates3,
            &N::from(4_000_000u64 + k as u64),
            &N::zero(),
            &N::from(10_000_000_000u64 + k as u64),
            &N::zero(),
            k % 3,
            (k + 1) % 3,
            &state,
        )
        .unwrap_err();
        assert_eq!(error.0, "CURVE_NG_ZERO_INPUT");
    }
    assert_eq!(distinct.len(), 10);
    eprintln!("rejection-code probes per mutation=10");
}
