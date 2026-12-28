#![allow(clippy::too_many_arguments)]

//! Existing fixed coverage was checked before adding this file.  `curve_standalone.rs`,
//! `curve_plain_exact_out_standalone.rs`, `curve_multi_standalone.rs`,
//! `curve_ng_standalone.rs`, `curve_crypto_*`, `stable_differential.rs`,
//! `stable_exact_out.rs`, `balancer_*`, `weighted_*`, `aerodrome*.rs`, and
//! `velodrome_differential.rs` already exercise fixtures, source replays and
//! boundary cases.  This file adds fixed-seed randomized independent formulas
//! and state checks rather than duplicating those fixture corpora.

use num_bigint::BigUint;
use num_traits::{One, Zero};
use xone_protocol_math::{curve_multi, curve_ng, curve_plain};

pub(crate) type N = BigUint;

#[path = "curve_random_differential/balancer.rs"]
mod balancer;
#[path = "curve_random_differential/crypto2.rs"]
mod crypto2;
#[path = "curve_random_differential/reference.rs"]
mod reference;
#[path = "curve_random_differential/solidly.rs"]
mod solidly;

#[derive(Clone)]
pub(crate) struct Rng(pub(crate) u64);
impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
    fn decimal(&mut self) -> u32 {
        [6, 8, 18][(self.next() % 3) as usize]
    }
    fn rate(dec: u32) -> N {
        // Curve's fixed multiplier is 10^(36-dec), so xp = balance * rate / 1e18.
        N::from(10u8).pow(36 - dec)
    }
    fn pool(&mut self, n: usize) -> (Vec<N>, Vec<N>) {
        let mut b = Vec::with_capacity(n);
        let mut r = Vec::with_capacity(n);
        for _ in 0..n {
            let dec = self.decimal();
            let unit = N::from(10u64.pow(dec));
            // One random factor gives at most 100x reserve imbalance between
            // coins while retaining a broad absolute-reserve range.
            let skew = 1 + self.next() % 100;
            b.push(unit * skew * 1_000_000u64);
            r.push(Self::rate(dec));
        }
        (b, r)
    }
    fn fraction(&mut self, reserve: &N) -> N {
        match self.next() % 16 {
            0 => N::one(),
            1..=3 => N::from(2u64 + self.next() % 3),
            4..=9 => {
                let denominator = N::from(10u64).pow(1 + (self.next() % 6) as u32);
                (reserve / denominator).max(N::one())
            }
            _ => {
                let f = 1 + self.next() % 30;
                (reserve * f / 100u8).max(N::one())
            }
        }
    }
}

fn assert_error_codes() {
    let z = N::zero();
    let one = N::from(1u64) << 60usize;
    let q = curve_plain::quote_exact_in(
        [&one, &one],
        [&N::from(1u64), &N::from(1u64)],
        &N::from(100u32),
        4_000_000,
        5_000_000_000,
        &z,
        true,
    );
    assert_eq!(q.unwrap_err().0, "CURVE_INPUT_DUST");
    let b = vec![N::from(10u64.pow(18)); 3];
    let r = vec![N::from(1u64); 3];
    let q = curve_multi::quote_exact_in(
        &b,
        &N::from(100u32),
        &r,
        &N::from(4_000_000u64),
        &N::from(5_000_000_000u64),
        &z,
        0,
        1,
    );
    assert_eq!(q.unwrap_err().0, "CURVE_INPUT_DUST");
    let state = curve_ng::NgOracleState {
        stored_balances: b[..2].to_vec(),
        live_balances: vec![],
        stlink_shares: None,
        admin_balances: vec![z.clone(); 2],
        last_prices_packed: vec![z.clone()],
        last_d_packed: z.clone(),
        ma_last_time: z,
        ma_exp_time: 0,
        d_ma_time: 0,
        timestamp: 1,
    };
    let q = curve_ng::quote_full_exact_out(
        &b[..2],
        &N::from(100u32),
        &r[..2],
        &N::from(4_000_000u64),
        &N::from(5_000_000_000u64),
        &N::from(10_000_000_000u64),
        &N::zero(),
        0,
        1,
        &state,
    );
    assert_eq!(q.unwrap_err().0, "CURVE_EXACT_OUT_ZERO");
}

#[test]
fn curve_fixed_rejection_error_codes() {
    assert_error_codes();
}

#[derive(Default)]
struct SplitStats {
    checked: usize,
    gain_count: usize,
    max_ratio_scaled: N,
}

fn split_check<F>(
    b: &[N],
    input: &N,
    whole: &N,
    fee_rate: &N,
    fee_denominator: &N,
    stats: &mut SplitStats,
    mut q: F,
) where
    F: FnMut(&[N], &N) -> Option<(N, Vec<N>, N)>,
{
    if input <= &N::one() {
        return;
    }
    let half = input / 2u8;
    let Some((a, nb, fee_a)) = q(b, &half) else {
        return;
    };
    let Some((c, _, fee_c)) = q(&nb, &(input - &half)) else {
        return;
    };
    stats.checked += 1;
    let total = &a + &c;
    if total > *whole {
        let gain = &total - whole;
        stats.gain_count += 1;
        let ratio = gain.clone() * N::from(reference::P) / whole;
        if ratio > stats.max_ratio_scaled {
            stats.max_ratio_scaled = ratio;
        }
        let max_fee = fee_rate.max(&fee_a).max(&fee_c);
        // Any split gain is funded by LP fee retained after the first leg.
        // With fee r/FD, retained liquidity is at most r/(FD-r) of the
        // one-shot output. Two final atom floors add at most two atoms.
        let bound = whole * max_fee / (fee_denominator - max_fee) + 2u8;
        assert!(
            gain <= bound,
            "split gain exceeds retained-fee bound gain={gain} bound={bound} whole={whole} input={input}"
        );
    }
}

#[test]
fn curve_plain_random_differential_exact_in_and_out() {
    let mut rng = Rng(0x706c61696e5f726e);
    let mut good_in = 0;
    let mut good_out = 0;
    let mut dust_rejected = 0;
    let mut split_stats = SplitStats::default();
    for k in 0..300 {
        let (bv, rv) = rng.pool(2);
        let b: [N; 2] = [bv[0].clone(), bv[1].clone()];
        let r: [N; 2] = [rv[0].clone(), rv[1].clone()];
        let amp = N::from(100u64 + rng.next() % 999_999);
        let fee = 4_000_000 + rng.next() % 96_000_001;
        let zfo = k % 2 == 0;
        let input = rng.fraction(&b[if zfo { 0 } else { 1 }]);
        let rf = reference::plain_quote(
            &b,
            &amp,
            &r,
            &N::from(fee),
            &N::from(5_000_000_000u64),
            &input,
            zfo,
        );
        let q = match curve_plain::quote_exact_in(
            [&b[0], &b[1]],
            [&r[0], &r[1]],
            &amp,
            fee,
            5_000_000_000,
            &input,
            zfo,
        ) {
            Ok(q) => q,
            Err(e) => {
                assert!(rf.out.is_zero(), "reference accepted plain ExactIn: {e:?}");
                assert_eq!(rf.next.to_vec(), b.to_vec(), "plain reference dust state");
                assert_eq!(e.0, "CURVE_INPUT_DUST");
                dust_rejected += 1;
                continue;
            }
        };
        assert_eq!(q.amount_out, rf.out);
        assert_eq!(q.next_balances.to_vec(), rf.next);
        if rf.out.is_zero() {
            // A positive normalized dy can still floor to zero raw output
            // after fees. It is not the source's CURVE_INPUT_DUST branch.
            dust_rejected += 1;
            continue;
        }
        let oi = if zfo { 1 } else { 0 };
        let inferred = &b[oi] - &q.next_balances[oi] - &q.amount_out;
        // PlainQuote has no fee field. Its independent fee_raw is verified by
        // the exact fee-subtracted amount_out, while admin_raw is observable
        // from the internal post-balance above.
        assert_eq!(inferred, rf.admin_raw);
        split_check(
            &b,
            &input,
            &q.amount_out,
            &N::from(fee),
            &N::from(reference::FD),
            &mut split_stats,
            |bb, ii| {
                let rb = [bb[0].clone(), bb[1].clone()];
                let rr = reference::plain_quote(
                    &rb,
                    &amp,
                    &r,
                    &N::from(fee),
                    &N::from(5_000_000_000u64),
                    ii,
                    zfo,
                );
                Some((rr.out, rr.next, rr.fee_rate))
            },
        );
        good_in += 1;
        let target = rf.out;
        assert!(
            !target.is_zero(),
            "reference produced unreachable plain target"
        );
        let (pi, pq) = curve_plain::quote_exact_out(
            [&b[0], &b[1]],
            [&r[0], &r[1]],
            &amp,
            fee,
            5_000_000_000,
            &target,
            zfo,
        )
        .unwrap_or_else(|e| panic!("reachable plain ExactOut rejected: {e:?}"));
        assert_eq!(pq.amount_out, target);
        let rf2 = reference::plain_quote(
            &b,
            &amp,
            &r,
            &N::from(fee),
            &N::from(5_000_000_000u64),
            &pi,
            zfo,
        );
        assert_eq!(pq.next_balances.to_vec(), rf2.next);
        assert_eq!(
            reference::plain_quote(
                &b,
                &amp,
                &r,
                &N::from(fee),
                &N::from(5_000_000_000u64),
                &pi,
                zfo,
            )
            .out,
            target
        );
        if pi > N::one() {
            let prev = &pi - 1u8;
            let p = curve_plain::quote_exact_in(
                [&b[0], &b[1]],
                [&r[0], &r[1]],
                &amp,
                fee,
                5_000_000_000,
                &prev,
                zfo,
            );
            assert!(p.map_or(true, |x| x.amount_out < target));
        }
        good_out += 1;
        if good_in >= 220 && good_out >= 220 {
            break;
        }
    }
    assert!(good_in >= 200 && good_out >= 200);
    eprintln!(
        "Curve plain split_checked={} gains={} max_gain_ratio_scaled={} dust_rejected={}",
        split_stats.checked, split_stats.gain_count, split_stats.max_ratio_scaled, dust_rejected
    );
}

fn multi_run(n: usize, seed: u64) {
    let mut rng = Rng(seed);
    let mut gi = 0;
    let mut go = 0;
    let mut dust_rejected = 0;
    let mut split_stats = SplitStats::default();
    for k in 0..300 {
        let (b, r) = rng.pool(n);
        let amp = N::from(100u64 + rng.next() % 999_999);
        let fee = N::from(1_000_000u64 + rng.next() % 99_000_001);
        let admin = N::from(5_000_000_000u64);
        let i = k % n;
        let input = rng.fraction(&b[i]);
        let j = (i + 1) % n;
        let rf = reference::old_quote(&b, &amp, &r, &fee, &admin, &input, i, j);
        let q = match curve_multi::quote_exact_in(&b, &amp, &r, &fee, &admin, &input, i, j) {
            Ok(q) => q,
            Err(e) => {
                assert!(rf.out.is_zero(), "reference accepted multi ExactIn: {e:?}");
                assert_eq!(rf.next, b, "multi reference dust state");
                assert_eq!(e.0, "CURVE_INPUT_DUST");
                dust_rejected += 1;
                continue;
            }
        };
        assert_eq!(q.amount_out, rf.out);
        assert_eq!(q.next_balances, rf.next);
        if rf.out.is_zero() {
            // Fee and raw-decimal floors can produce a valid zero-output
            // callback after the normalized dust check has passed.
            dust_rejected += 1;
            continue;
        }
        assert_eq!(q.fee_amount, rf.fee_raw);
        assert_eq!(q.admin_fee_amount, rf.admin_raw);
        gi += 1;
        let target = rf.out;
        assert!(
            !target.is_zero(),
            "reference produced unreachable multi target"
        );
        let q2 = curve_multi::quote_exact_out(&b, &amp, &r, &fee, &admin, &target, i, j)
            .unwrap_or_else(|e| panic!("reachable multi ExactOut rejected: {e:?}"));
        let rf2 = reference::old_quote(&b, &amp, &r, &fee, &admin, &q2.amount_in, i, j);
        assert_eq!(rf2.out, target);
        assert_eq!(q2.next_balances, rf2.next);
        if q2.amount_in > N::one() {
            let prev = &q2.amount_in - 1u8;
            let p = curve_multi::quote_exact_in(&b, &amp, &r, &fee, &admin, &prev, i, j);
            assert!(p.map_or(true, |x| x.amount_out < target));
        }
        go += 1;
        split_check(
            &b,
            &input,
            &q.amount_out,
            &fee,
            &N::from(reference::FD),
            &mut split_stats,
            |bb, ii| {
                let rr = reference::old_quote(bb, &amp, &r, &fee, &admin, ii, i, j);
                Some((rr.out, rr.next, rr.fee_rate))
            },
        );
        if gi >= 220 && go >= 220 {
            break;
        }
    }
    assert!(gi >= 200 && go >= 200);
    eprintln!(
        "Curve multi n={n} split_checked={} gains={} max_gain_ratio_scaled={} dust_rejected={}",
        split_stats.checked, split_stats.gain_count, split_stats.max_ratio_scaled, dust_rejected
    );
}

#[test]
fn curve_multi_random_differential_exact_in_and_out() {
    multi_run(3, 0x6d756c74695f3333);
    multi_run(4, 0x6d756c74695f3434);
}

#[test]
fn curve_ng_random_differential_exact_in_and_out() {
    let mut rng = Rng(0x6e675f72616e646f);
    let mut gi = 0;
    let mut go = 0;
    let mut dust_rejected = 0;
    let mut split_stats = SplitStats::default();
    for k in 0..240 {
        let (b, r) = rng.pool(3);
        let amp = N::from(100u64 + rng.next() % 999_999);
        let fee = N::from(1_000_000u64 + rng.next() % 99_000_001);
        let admin = N::from(5_000_000_000u64);
        let mult = N::from(10_000_000_000u64 + rng.next() % 10_000_000_001);
        let i = k % 3;
        let input = rng.fraction(&b[i]);
        let j = (i + 1) % 3;
        let rf = reference::ng_quote(&b, &amp, &r, &fee, &admin, &mult, &input, i, j);
        let q = match curve_ng::quote_exact_in(&b, &amp, &r, &fee, &admin, &mult, &input, i, j) {
            Ok(q) => q,
            Err(e) => {
                assert!(rf.out.is_zero(), "reference accepted NG ExactIn: {e:?}");
                assert_eq!(rf.next, b, "NG reference dust state");
                assert_eq!(e.0, "CURVE_INPUT_DUST");
                dust_rejected += 1;
                continue;
            }
        };
        assert_eq!(q.amount_out, rf.out);
        assert_eq!(q.next_balances, rf.next);
        if rf.out.is_zero() {
            // This is distinct from NG's normalized-input dust rejection.
            dust_rejected += 1;
            continue;
        }
        assert_eq!(q.admin_fee_amount, rf.admin_raw);
        assert_eq!(q.fee_rate, rf.fee_rate);
        // NG exposes fee_rate rather than fee atoms. Together with the
        // independent fee_raw and exact amount_out this verifies the fee.
        gi += 1;
        let state = curve_ng::NgOracleState {
            stored_balances: b.clone(),
            live_balances: vec![],
            stlink_shares: None,
            admin_balances: vec![N::zero(); 3],
            last_prices_packed: vec![N::zero(); 2],
            last_d_packed: N::zero(),
            ma_last_time: N::zero(),
            ma_exp_time: 0,
            d_ma_time: 0,
            timestamp: 1,
        };
        let target = rf.out;
        assert!(
            !target.is_zero(),
            "reference produced unreachable NG target"
        );
        let q2 = curve_ng::quote_full_exact_out(
            &b, &amp, &r, &fee, &admin, &mult, &target, i, j, &state,
        )
        .unwrap_or_else(|e| panic!("reachable NG ExactOut rejected: {e:?}"));
        assert_eq!(q2.amount_out, target);
        let rf2 = reference::ng_quote(&b, &amp, &r, &fee, &admin, &mult, &q2.amount_in, i, j);
        assert_eq!(rf2.out, target);
        assert_eq!(q2.next_balances, rf2.next);
        if q2.amount_in > N::one() {
            let prev = &q2.amount_in - 1u8;
            let p = curve_ng::quote_exact_in(&b, &amp, &r, &fee, &admin, &mult, &prev, i, j);
            assert!(p.map_or(true, |x| x.amount_out < target));
        }
        go += 1;
        split_check(
            &b,
            &input,
            &q.amount_out,
            &fee,
            &N::from(reference::FD),
            &mut split_stats,
            |bb, ii| {
                let rr = reference::ng_quote(bb, &amp, &r, &fee, &admin, &mult, ii, i, j);
                Some((rr.out, rr.next, rr.fee_rate))
            },
        );
        if gi >= 220 && go >= 220 {
            break;
        }
    }
    assert!(gi >= 200 && go >= 200);
    eprintln!(
        "Curve NG split_checked={} gains={} max_gain_ratio_scaled={} dust_rejected={}",
        split_stats.checked, split_stats.gain_count, split_stats.max_ratio_scaled, dust_rejected
    );
}
