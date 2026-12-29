//! Pancake Infinity Bin independent sparse-bin reference.
//! Existing fixed coverage is in `infinity_bin*.rs`.

use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use std::collections::BTreeMap;
use xone_domain::Amount;
use xone_protocol_math::infinity_bin_exact_out::quote_exact_out_with_active;
use xone_protocol_math::infinity_bin_multi::{self, BinReserves, MultiBinState};

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn range(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}
fn ceil(a: &BigUint, b: &BigUint) -> BigUint {
    (a + b - 1u8) / b
}
fn price(id: u32, step: u16) -> BigUint {
    let e = i64::from(id) - (1 << 23);
    if e == 0 {
        return BigUint::one() << 128;
    };
    let scale = BigUint::one() << 128usize;
    let max = (BigUint::one() << 256usize) - 1u8;
    let base = &scale + BigUint::from(step) * &scale / 10_000u32;
    let mut sq = &max / &base;
    let mut v = scale.clone();
    for bit in 0..20 {
        if e.unsigned_abs() & (1 << bit) != 0 {
            v = (&v * &sq) >> 128usize;
        }
        sq = (&sq * &sq) >> 128usize;
    }
    if e > 0 {
        max / v
    } else {
        v
    }
}
#[derive(Clone)]
struct B {
    x: BigUint,
    y: BigUint,
}
#[derive(Clone)]
struct S {
    active: u32,
    step: u16,
    lp: u32,
    p0: u32,
    p1: u32,
    max: u32,
    bins: BTreeMap<u32, B>,
}
struct Q {
    out: BigUint,
    input: BigUint,
    protocol: BigUint,
    next: S,
    fee: u32,
    steps: u32,
    fills: Vec<F>,
}
#[derive(Clone)]
struct F {
    id: u32,
    input: BigUint,
    output: BigUint,
    fee: BigUint,
    protocol: BigUint,
    price: BigUint,
}
fn count_error(counts: &mut BTreeMap<String, usize>, code: &str) {
    *counts.entry(code.to_owned()).or_default() += 1;
}
fn reference_in(s: &S, input: &BigUint, zero: bool) -> Result<Q, &'static str> {
    if input.is_zero() {
        return Err("INFINITY_BIN_INPUT");
    }
    let mut n = s.clone();
    let mut left = input.clone();
    let mut out = BigUint::zero();
    let mut pf_total = BigUint::zero();
    let protocol = if zero { s.p0 } else { s.p1 };
    let fee = protocol + s.lp - protocol * s.lp / 1_000_000;
    let factor = BigUint::from(1_000_000u32 - fee);
    let scale = BigUint::one() << 128usize;
    let mut fills = Vec::new();
    for (step_index, _) in (0..n.max).enumerate() {
        let steps = (step_index + 1) as u32;
        let id = n.active;
        if let Some(b) = n.bins.get_mut(&id) {
            let available = if zero { b.y.clone() } else { b.x.clone() };
            if !available.is_zero() {
                let p = price(id, n.step);
                let max_net = if zero {
                    ceil(&(&available * &scale), &p)
                } else {
                    ceil(&(&available * &p), &scale)
                };
                let max_fee = ceil(&(&max_net * fee), &factor);
                let max_in = &max_net + &max_fee;
                let (used, got, total_fee) = if left >= max_in {
                    (max_in, available, max_fee)
                } else {
                    let f = ceil(&(&left * fee), &BigUint::from(1_000_000u32));
                    let net = &left - &f;
                    let got = if zero {
                        (&net * &p) / &scale
                    } else {
                        (&net * &scale) / &p
                    };
                    if got > available {
                        return Err("INFINITY_BIN_REFERENCE_OUTPUT_OVERFLOW");
                    }
                    (left.clone(), got, f)
                };
                let pf = if fee == 0 {
                    BigUint::zero()
                } else {
                    &total_fee * protocol / fee
                };
                if zero {
                    b.x += &used - &pf;
                    b.y -= &got
                } else {
                    b.y += &used - &pf;
                    b.x -= &got
                }
                left -= &used;
                out += &got;
                pf_total += &pf;
                fills.push(F {
                    id,
                    input: used,
                    output: got,
                    fee: total_fee,
                    protocol: pf,
                    price: p,
                });
            }
        }
        if left.is_zero() {
            if out.is_zero() {
                return Err("INFINITY_BIN_ZERO_OUTPUT");
            }
            return Ok(Q {
                out,
                input: input.clone(),
                protocol: pf_total,
                next: n,
                fee,
                steps,
                fills,
            });
        }
        let next = if zero {
            n.bins.range(..id).next_back()
        } else {
            n.bins
                .range((std::ops::Bound::Excluded(id), std::ops::Bound::Unbounded))
                .next()
        };
        let Some(next) = next else {
            return Err("INFINITY_BIN_OUT_OF_LIQUIDITY");
        };
        n.active = *next.0;
    }
    Err("INFINITY_BIN_STEP_BUDGET")
}
fn reference_out(s: &S, target: &BigUint, zero: bool) -> Result<Q, &'static str> {
    if target.is_zero() || target > &((BigUint::one() << 127usize) - 1u8) {
        return Err("INFINITY_BIN_INPUT");
    }
    let mut n = s.clone();
    let mut left = target.clone();
    let mut input = BigUint::zero();
    let mut out = BigUint::zero();
    let mut pf_total = BigUint::zero();
    let protocol = if zero { s.p0 } else { s.p1 };
    let fee = protocol + s.lp - protocol * s.lp / 1_000_000;
    let factor = BigUint::from(1_000_000u32 - fee);
    let scale = BigUint::one() << 128usize;
    let mut fills = Vec::new();
    for (step_index, _) in (0..n.max).enumerate() {
        let steps = (step_index + 1) as u32;
        let id = n.active;
        if let Some(b) = n.bins.get_mut(&id) {
            let available = if zero { b.y.clone() } else { b.x.clone() };
            if !available.is_zero() {
                let p = price(id, n.step);
                let got = if left < available {
                    left.clone()
                } else {
                    available.clone()
                };
                let net = if zero {
                    ceil(&(&got * &scale), &p)
                } else {
                    ceil(&(&got * &p), &scale)
                };
                let total_fee = ceil(&(&net * fee), &factor);
                let used = &net + &total_fee;
                let pf = if fee == 0 {
                    BigUint::zero()
                } else {
                    &total_fee * protocol / fee
                };
                if zero {
                    b.x += &used - &pf;
                    b.y -= &got
                } else {
                    b.y += &used - &pf;
                    b.x -= &got
                }
                left -= &got;
                input += &used;
                out += &got;
                pf_total += &pf;
                fills.push(F {
                    id,
                    input: used,
                    output: got,
                    fee: total_fee,
                    protocol: pf,
                    price: p,
                });
            }
        }
        if left.is_zero() {
            return Ok(Q {
                out,
                input,
                protocol: pf_total,
                next: n,
                fee,
                steps,
                fills,
            });
        }
        let next = if zero {
            n.bins.range(..id).next_back()
        } else {
            n.bins
                .range((std::ops::Bound::Excluded(id), std::ops::Bound::Unbounded))
                .next()
        };
        let Some(next) = next else {
            return Err("INFINITY_BIN_OUT_OF_LIQUIDITY");
        };
        n.active = *next.0;
    }
    Err("INFINITY_BIN_STEP_BUDGET")
}
fn state(r: &mut Rng) -> S {
    let active = if r.range(2) == 0 {
        (1 << 23) - 1 - r.range(3_000) as u32
    } else {
        (1 << 23) + 1 + r.range(3_000) as u32
    };
    let step = 1 + r.range(100) as u16;
    let mut ids = Vec::new();
    let active_has_liquidity = r.range(4) != 0;
    if active_has_liquidity {
        ids.push(active);
    }
    let mut id = active;
    for _ in 0..2 {
        id = id.saturating_sub(1 + r.range(100) as u32);
        ids.push(id);
    }
    id = active;
    for _ in 0..3 {
        id = id.saturating_add(1 + r.range(100) as u32);
        ids.push(id);
    }
    if r.range(4) != 0 {
        ids.push(active);
    }
    ids.sort();
    ids.dedup();
    let mut bins = BTreeMap::new();
    for (j, id) in ids.into_iter().enumerate() {
        bins.insert(
            id,
            B {
                x: (100_000 + r.range(4_000_000) + (j as u64) * 10).into(),
                y: (100_000 + r.range(4_000_000)).into(),
            },
        );
    }
    S {
        active,
        step,
        lp: r.range(80_000) as u32,
        p0: r.range(3_000) as u32,
        p1: r.range(3_000) as u32,
        max: 16,
        bins,
    }
}
fn max_input_for_bin(s: &S, id: u32, zero: bool) -> BigUint {
    let b = s.bins.get(&id).unwrap();
    let available = if zero { &b.y } else { &b.x };
    let p = price(id, s.step);
    let scale = BigUint::one() << 128usize;
    let net = if zero {
        ceil(&(available * &scale), &p)
    } else {
        ceil(&(available * &p), &scale)
    };
    let protocol = if zero { s.p0 } else { s.p1 };
    let fee = protocol + s.lp - protocol * s.lp / 1_000_000;
    let factor = BigUint::from(1_000_000u32 - fee);
    &net + ceil(&(&net * fee), &factor)
}
fn full_input(s: &S, zero: bool) -> BigUint {
    let mut ids: Vec<u32> = if zero {
        s.bins.range(..=s.active).map(|(id, _)| *id).rev().collect()
    } else {
        s.bins.range(s.active..).map(|(id, _)| *id).collect()
    };
    ids.retain(|id| {
        let b = s.bins.get(id).unwrap();
        if zero {
            !b.y.is_zero()
        } else {
            !b.x.is_zero()
        }
    });
    ids.into_iter()
        .map(|id| max_input_for_bin(s, id, zero))
        .sum()
}
fn max_output(s: &S, zero: bool) -> BigUint {
    s.bins
        .iter()
        .filter_map(|(id, b)| {
            let in_direction = if zero {
                *id <= s.active
            } else {
                *id >= s.active
            };
            if !in_direction {
                return None;
            }
            Some(if zero { b.y.clone() } else { b.x.clone() })
        })
        .sum()
}
fn actual(s: &S) -> MultiBinState {
    MultiBinState {
        active_id: s.active,
        bin_step: s.step,
        lp_fee: s.lp,
        protocol_fee0: s.p0,
        protocol_fee1: s.p1,
        max_steps: s.max,
        tree_min_id: 0,
        tree_max_id: 0xffffff,
        bins: s
            .bins
            .iter()
            .map(|(id, b)| {
                (
                    *id,
                    BinReserves {
                        reserve0: Amount(b.x.clone()),
                        reserve1: Amount(b.y.clone()),
                    },
                )
            })
            .collect(),
    }
}

fn assert_swap(got: &xone_protocol_math::infinity_bin_multi::MultiBinSwap, want: &Q) {
    assert_eq!(got.amount_out.0, want.out);
    assert_eq!(got.consumed_in.0, want.input);
    assert!(got.remaining_in.0.is_zero());
    assert_eq!(got.protocol_amount.0, want.protocol);
    assert_eq!(got.swap_fee, want.fee);
    assert_eq!(got.steps, want.steps);
    assert_eq!(got.bin_fills.len(), want.fills.len());
    for (actual, expected) in got.bin_fills.iter().zip(&want.fills) {
        assert_eq!(actual.id, expected.id);
        assert_eq!(actual.amount_in.0, expected.input);
        assert_eq!(actual.amount_out.0, expected.output);
        assert_eq!(actual.total_fee.0, expected.fee);
        assert_eq!(actual.protocol_amount.0, expected.protocol);
        assert_eq!(actual.price_x128.0, expected.price);
    }
    assert!(got.detached_active.is_none());
    assert_eq!(got.next_state, actual(&want.next));
}

fn assert_exact_out_case(s: &S, target: BigUint, zero: bool) {
    let expected = reference_out(s, &target, zero);
    let actual = quote_exact_out_with_active(&actual(s), &Amount(target), zero, None);
    match (expected, actual) {
        (Ok(expected), Ok(actual)) => {
            assert_swap(&actual, &expected);
            let forward = reference_in(s, &expected.input, zero).unwrap();
            assert!(forward.out >= expected.out);
            if !expected.input.is_zero() {
                match reference_in(s, &(&expected.input - 1u8), zero) {
                    Ok(previous) => assert!(previous.out < expected.out),
                    Err(code) => {
                        if expected.input == BigUint::one() {
                            assert_eq!(code, "INFINITY_BIN_INPUT");
                        } else {
                            assert_eq!(code, "INFINITY_BIN_ZERO_OUTPUT");
                        }
                    }
                }
            }
        }
        (Err(code), Err(actual)) => assert_eq!(actual.0, code),
        (Err(code), Ok(_)) => panic!("expected {code}"),
        (Ok(_), Err(error)) => panic!("unexpected {error}"),
    }
}

#[test]
fn infinity_bin_random_sparse_exact_in_out_both_directions() {
    let mut rng = Rng(0x1a2b3c4d);
    let mut success = [0usize; 2];
    let mut exact = [0usize; 2];
    let mut active_only = [0usize; 2];
    let mut crossed_bins = [0usize; 2];
    let mut exact_minus = [0usize; 2];
    let mut exact_exhausted = [0usize; 2];
    let mut exact_plus_rejected = [0usize; 2];
    let mut rejected = 0;
    let mut zero_rejected = 0;
    let mut step_rejected = 0;
    let mut target_rejected = 0;
    let mut illegal_rejected = 0;
    let mut overflow_rejected = 0;
    let mut same_sequences = [0usize; 2];
    let mut reverse_sequences = [0usize; 2];
    let mut random_target_success = [0usize; 2];
    let mut max_target_success = [0usize; 2];
    let mut max_minus_success = [0usize; 2];
    let mut max_plus_rejected = [0usize; 2];
    let mut error_counts = BTreeMap::new();
    for zero in [true, false] {
        for _ in 0..10 {
            let s = state(&mut rng);
            let expected = reference_in(&s, &BigUint::zero(), zero);
            let actual = infinity_bin_multi::quote_exact_in(&actual(&s), &Amount::zero(), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    zero_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected rejection"),
            }
        }
    }
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..20 {
            let s = state(&mut rng);
            let max = max_output(&s, zero);
            assert!(max > BigUint::one());
            assert_exact_out_case(&s, &max - 1u8, zero);
            max_minus_success[d] += 1;
            assert_exact_out_case(&s, max.clone(), zero);
            max_target_success[d] += 1;
            let too_much = &max + 1u8;
            let expected = reference_out(&s, &too_much, zero);
            let actual = quote_exact_out_with_active(&actual(&s), &Amount(too_much), zero, None);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    max_plus_rejected[d] += 1;
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
                (Ok(_), Ok(_)) => panic!("expected maximum+1 rejection"),
            }
            let random_target = BigUint::from(1 + rng.range(max.to_u64().unwrap()));
            assert_exact_out_case(&s, random_target, zero);
            random_target_success[d] += 1;
        }
    }
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..20 {
            let s = state(&mut rng);
            let full = full_input(&s, zero);
            assert!(full > BigUint::one());
            let expected_minus = reference_in(&s, &(&full - 1u8), zero);
            let actual_minus = infinity_bin_multi::quote_exact_in(
                &actual(&s),
                &Amount((&full - 1u8).clone()),
                zero,
            );
            match (expected_minus, actual_minus) {
                (Ok(expected), Ok(actual)) => {
                    assert_swap(&actual, &expected);
                    exact_minus[d] += 1;
                }
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code)
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
            }
            let expected = reference_in(&s, &full, zero);
            let actual_full =
                infinity_bin_multi::quote_exact_in(&actual(&s), &Amount(full.clone()), zero);
            match (expected, actual_full) {
                (Ok(expected), Ok(actual)) => {
                    assert_swap(&actual, &expected);
                    exact_exhausted[d] += 1;
                    if expected.fills.len() >= 2 {
                        crossed_bins[d] += 1;
                    }
                }
                (Err(code), Err(actual)) => {
                    panic!("exact exhaustion expected {code}, got {}", actual.0)
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
            }
            let too_much = &full + 1u8;
            let expected = reference_in(&s, &too_much, zero);
            let actual = infinity_bin_multi::quote_exact_in(&actual(&s), &Amount(too_much), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code);
                    exact_plus_rejected[d] += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
                (Ok(_), Ok(_)) => panic!("expected exact exhaustion +1 rejection"),
            }
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let mut bad = state(&mut rng);
            bad.step = 0;
            let expected = "INFINITY_BIN_STATE";
            let actual =
                infinity_bin_multi::quote_exact_in(&actual(&bad), &Amount(BigUint::one()), zero);
            assert_eq!(actual.unwrap_err().0, expected);
            count_error(&mut error_counts, expected);
            rejected += 1;
            illegal_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let s = state(&mut rng);
            let wide = Amount(BigUint::one() << 127usize);
            let expected = "INFINITY_BIN_INPUT";
            let actual = infinity_bin_multi::quote_exact_in(&actual(&s), &wide, zero);
            assert_eq!(actual.unwrap_err().0, expected);
            count_error(&mut error_counts, expected);
            rejected += 1;
            overflow_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let s = state(&mut rng);
            let max_out: BigUint = s
                .bins
                .values()
                .map(|b| if zero { &b.y } else { &b.x })
                .sum::<BigUint>()
                + 1u8;
            let expected = reference_out(&s, &max_out, zero);
            let actual = quote_exact_out_with_active(&actual(&s), &Amount(max_out), zero, None);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected max+1 rejection"),
            }
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let s = state(&mut rng);
            let target = BigUint::one() << 127usize;
            let expected = reference_out(&s, &target, zero);
            let actual = quote_exact_out_with_active(&actual(&s), &Amount(target), zero, None);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected target rejection"),
            }
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let mut s = state(&mut rng);
            s.max = 0;
            let expected = reference_in(&s, &BigUint::from(100_000_000u64), zero);
            let actual = infinity_bin_multi::quote_exact_in(
                &actual(&s),
                &Amount(100_000_000u64.into()),
                zero,
            );
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    step_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected step rejection"),
            }
        }
    }
    for i in 0..500u64 {
        for (d, zero) in [true, false].into_iter().enumerate() {
            let s = state(&mut rng);
            let input = BigUint::from(if i % 12 == 0 {
                1
            } else {
                10_000 + rng.range(3_000_000)
            });
            let er = reference_in(&s, &input, zero);
            let ar = infinity_bin_multi::quote_exact_in(&actual(&s), &Amount(input.clone()), zero);
            match (er, ar) {
                (Ok(e), Ok(q)) => {
                    assert_swap(&q, &e);
                    success[d] += 1;
                    if e.fills.len() == 1 && e.fills[0].id == s.active {
                        active_only[d] += 1;
                    }
                    if e.fills.len() >= 2 {
                        crossed_bins[d] += 1;
                    }
                    let target = e.out.clone();
                    let eo = quote_exact_out_with_active(
                        &actual(&s),
                        &Amount(target.clone()),
                        zero,
                        None,
                    )
                    .unwrap();
                    let eo_ref = reference_out(&s, &target, zero).unwrap();
                    assert_swap(&eo, &eo_ref);
                    let f = reference_in(&s, &eo.consumed_in.0, zero).unwrap();
                    assert!(f.out >= target);
                    if eo.consumed_in.0 > BigUint::zero() {
                        let prev = reference_in(&s, &(&eo.consumed_in.0 - 1u8), zero);
                        match prev {
                            Ok(x) => assert!(x.out < target),
                            Err(code) => {
                                // A one-atom predecessor can be rejected before
                                // producing output.  The reference error itself
                                // is the concrete reason, and therefore maps to
                                // zero output for the minimality check.
                                if eo.consumed_in.0 == BigUint::one() {
                                    assert_eq!(code, "INFINITY_BIN_INPUT");
                                } else {
                                    assert_eq!(code, "INFINITY_BIN_ZERO_OUTPUT");
                                }
                            }
                        }
                    }
                    exact[d] += 1;
                    if same_sequences[d] < 100 {
                        let second_input = BigUint::from(1_000 + rng.range(1_000_000));
                        let ref2 = reference_in(&e.next, &second_input, zero);
                        let actual2 = infinity_bin_multi::quote_exact_in(
                            &q.next_state,
                            &Amount(second_input.clone()),
                            zero,
                        );
                        match (ref2, actual2) {
                            (Ok(r2), Ok(a2)) => {
                                assert_swap(&a2, &r2);
                                same_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected second {code}"),
                            (Ok(_), Err(e)) => panic!("unexpected second {e}"),
                        }
                    }
                    if reverse_sequences[d] < 50 {
                        let second_input = BigUint::from(1_000 + rng.range(1_000_000));
                        let ref2 = reference_in(&e.next, &second_input, !zero);
                        let actual2 = infinity_bin_multi::quote_exact_in(
                            &q.next_state,
                            &Amount(second_input.clone()),
                            !zero,
                        );
                        match (ref2, actual2) {
                            (Ok(r2), Ok(a2)) => {
                                assert_swap(&a2, &r2);
                                reverse_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected reverse second {code}"),
                            (Ok(_), Err(e)) => panic!("unexpected reverse second {e}"),
                        }
                    }
                }
                (Err(code), Err(actual)) => {
                    count_error(&mut error_counts, code);
                    assert_eq!(actual.0, code)
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
            }
        }
    }
    println!(
        "Infinity exact-in={success:?} exact-out={exact:?} active_only={active_only:?} crossed_bins={crossed_bins:?} exact_minus={exact_minus:?} exact_exhausted={exact_exhausted:?} exact_plus_rejected={exact_plus_rejected:?} same_sequences={same_sequences:?} reverse_sequences={reverse_sequences:?} random_targets={random_target_success:?} max_targets={max_target_success:?} max_minus={max_minus_success:?} max_plus_rejected={max_plus_rejected:?} rejected={rejected} zero={zero_rejected} step={step_rejected} target={target_rejected} illegal={illegal_rejected} overflow={overflow_rejected} errors={error_counts:?}"
    );
    assert!(success.into_iter().all(|n| n >= 200));
    assert!(exact.into_iter().all(|n| n >= 200));
    assert!(active_only.into_iter().all(|n| n >= 50));
    assert!(crossed_bins.into_iter().all(|n| n >= 50));
    assert!(exact_minus.into_iter().all(|n| n >= 20));
    assert!(exact_exhausted.into_iter().all(|n| n >= 20));
    assert!(exact_plus_rejected.into_iter().all(|n| n >= 20));
    assert!(same_sequences.into_iter().all(|n| n >= 100));
    assert!(reverse_sequences.into_iter().all(|n| n >= 50));
    assert!(random_target_success.into_iter().all(|n| n >= 20));
    assert!(max_target_success.into_iter().all(|n| n >= 20));
    assert!(max_minus_success.into_iter().all(|n| n >= 20));
    assert!(max_plus_rejected.into_iter().all(|n| n >= 20));
    assert!(rejected >= 10);
    assert!(zero_rejected >= 10 && step_rejected >= 10);
    assert!(target_rejected >= 10);
    assert!(illegal_rejected >= 10 && overflow_rejected >= 10);
}

#[test]
fn infinity_bin_arbitrary_exact_out_targets_use_log_capacity_and_minimal_inputs() {
    let mut rng = Rng(0x8f31_2a77);
    let mut successes = [0usize; 2];
    let mut unreachable = [0usize; 2];
    let rejected = [0usize; 2];
    let mut errors = BTreeMap::<String, usize>::new();
    for (direction, zero) in [true, false].into_iter().enumerate() {
        for _state_index in 0..50 {
            let state = state(&mut rng);
            let maximum = max_output(&state, zero);
            assert!(maximum > BigUint::from(2u8));
            let bits = maximum.bits() as u64;
            let exponent = rng.range(bits) as usize;
            let base = (BigUint::one() << exponent).min(maximum.clone());
            let span = (&maximum - &base + 1u8).min(base.clone());
            let logarithmic = &base + BigUint::from(rng.range(span.to_u64().unwrap()));
            let targets = [
                BigUint::one(),
                BigUint::from(2u8),
                logarithmic,
                maximum.clone(),
                &maximum + 1u8,
            ];
            for target in targets {
                let expected = reference_out(&state, &target, zero);
                let got = quote_exact_out_with_active(
                    &actual(&state),
                    &Amount(target.clone()),
                    zero,
                    None,
                );
                match (expected, got) {
                    (Ok(expected), Ok(got)) => {
                        assert_eq!(got.amount_out.0, expected.out);
                        assert_eq!(got.consumed_in.0, expected.input);
                        assert_swap(&got, &expected);
                        let forward = reference_in(&state, &expected.input, zero)
                            .expect("exact-out input must be usable by exact-in");
                        assert!(forward.out >= target);
                        let forward_actual = infinity_bin_multi::quote_exact_in(
                            &actual(&state),
                            &Amount(expected.input.clone()),
                            zero,
                        )
                        .expect("production exact-in must accept exact-out input");
                        assert_swap(&forward_actual, &forward);
                        if expected.input > BigUint::one() {
                            match (
                                reference_in(&state, &(&expected.input - 1u8), zero),
                                infinity_bin_multi::quote_exact_in(
                                    &actual(&state),
                                    &Amount(&expected.input - 1u8),
                                    zero,
                                ),
                            ) {
                                (Ok(reference_previous), Ok(production_previous)) => {
                                    assert!(reference_previous.out < target);
                                    assert_swap(&production_previous, &reference_previous);
                                }
                                (Err(reference_error), Err(production_error)) => {
                                    assert_eq!(reference_error, production_error.0);
                                    assert!(matches!(
                                        reference_error,
                                        "INFINITY_BIN_INPUT" | "INFINITY_BIN_ZERO_OUTPUT"
                                    ));
                                }
                                (Err(reference), Ok(_)) => panic!(
                                    "exact-out predecessor reference rejected {reference} while production accepted"
                                ),
                                (Ok(_), Err(production)) => panic!(
                                    "exact-out predecessor reference accepted while production rejected {}",
                                    production.0
                                ),
                            }
                        }
                        successes[direction] += 1;
                    }
                    (Err(expected), Err(actual)) => {
                        assert_eq!(target, &maximum + 1u8, "reachable target was rejected");
                        assert_eq!(actual.0, expected);
                        *errors.entry(expected.to_owned()).or_default() += 1;
                        unreachable[direction] += 1;
                    }
                    (Ok(_), Err(actual)) => panic!(
                        "exact-out reference succeeded while production rejected {}",
                        actual.0
                    ),
                    (Err(expected), Ok(_)) => {
                        panic!("exact-out reference rejected {expected} while production accepted")
                    }
                }
            }
        }
        assert!(
            successes[direction] >= 150,
            "direction {zero} successes={} unreachable={} rejected={} errors={errors:?}",
            successes[direction],
            unreachable[direction],
            rejected[direction]
        );
        eprintln!(
            "infinity-bin direction zero_for_one={zero} success={} unreachable={} rejected={} errors={errors:?}",
            successes[direction],
            unreachable[direction],
            rejected[direction]
        );
    }
}
