//! LFJ v2.1 randomized independent reference.
//! Existing fixed coverage is in `lfj_differential.rs` and `lfj_exact_out.rs`.

use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use xone_domain::{
    lfj::{LfjBin, LfjOracle, LfjState},
    Amount, Pool,
};
use xone_protocol_math::{exact_out::quote_exact_out, lfj};

const SCALE: u32 = 10_000;
const PRECISION: u128 = 1_000_000_000_000_000_000;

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
fn field(v: &Amount, off: usize, bits: usize) -> u64 {
    ((&v.0 >> off) & ((BigUint::one() << bits) - 1u8))
        .to_u64()
        .unwrap()
}
fn set_field(v: &mut Amount, off: usize, bits: usize, value: u64) {
    let mask = ((BigUint::one() << bits) - 1u8) << off;
    let all = (BigUint::one() << 256usize) - 1u8;
    v.0 = (&v.0 & (&all ^ &mask)) | (BigUint::from(value) << off);
}
fn price(id: u32, step: u32) -> BigUint {
    let e = i64::from(id) - (1 << 23);
    if e == 0 {
        return BigUint::one() << 128;
    }
    let scale = BigUint::one() << 128usize;
    let max = (BigUint::one() << 256usize) - 1u8;
    let base = &scale + BigUint::from(step) * &scale / SCALE;
    let mut squared = &max / &base;
    let mut value = scale.clone();
    for bit in 0..20 {
        if e.unsigned_abs() & (1 << bit) != 0 {
            value = (&value * &squared) >> 128usize;
        }
        squared = (&squared * &squared) >> 128usize;
    }
    if e > 0 {
        max / value
    } else {
        value
    }
}
fn fee(parameters: &Amount, active: u32, reference_active: u32, step: u32) -> BigUint {
    let delta = u64::from(active).abs_diff(u64::from(reference_active));
    let volatility =
        (field(parameters, 132, 20) + delta * u64::from(SCALE)).min(field(parameters, 92, 20));
    let product = u128::from(volatility) * u128::from(step);
    let n = u128::from(field(parameters, 0, 16)) * u128::from(step) * 10_000_000_000u128
        + (product * product * u128::from(field(parameters, 54, 24))).div_ceil(100);
    n.into()
}
#[derive(Clone)]
struct RefBin {
    id: u32,
    x: BigUint,
    y: BigUint,
}
#[derive(Clone)]
struct RefState {
    parameters: Amount,
    step: u32,
    bins: Vec<RefBin>,
    raw0: BigUint,
    raw1: BigUint,
    protocol0: BigUint,
    protocol1: BigUint,
    max_steps: u32,
    timestamp: u64,
    oracle_samples: Vec<RefOracle>,
}
#[derive(Clone)]
struct RefOracle {
    index: u32,
    data: BigUint,
}
struct Quote {
    out: BigUint,
    input: BigUint,
    next: RefState,
    fills: usize,
}

fn reference_parameters(s: &RefState) -> Amount {
    let mut parameters = s.parameters.clone();
    let active = field(&parameters, 232, 24) as u32;
    let elapsed = s.timestamp - field(&parameters, 176, 40);
    if elapsed >= field(&parameters, 16, 12) {
        set_field(&mut parameters, 152, 24, u64::from(active));
        let reference = if elapsed < field(&parameters, 28, 12) {
            field(&parameters, 112, 20) * field(&parameters, 40, 14) / 10_000
        } else {
            0
        };
        set_field(&mut parameters, 132, 20, reference);
    }
    set_field(&mut parameters, 176, 40, s.timestamp);
    parameters
}

fn update_oracle(s: &mut RefState, active: u32) -> Result<(), &'static str> {
    let id = field(&s.parameters, 216, 16) as u32;
    if id == 0 {
        return Ok(());
    }
    let index = s
        .oracle_samples
        .iter()
        .position(|sample| sample.index == id)
        .ok_or("LFJ_ORACLE_MISSING")?;
    let mut sample = Amount(s.oracle_samples[index].data.clone());
    let mut created = field(&sample, 216, 40);
    let mut lifetime = field(&sample, 208, 8);
    let last = created.checked_add(lifetime).ok_or("LFJ_ORACLE_CLOCK")?;
    if s.timestamp > last {
        let delta = s.timestamp - last;
        let original_active = field(&s.parameters, 232, 24);
        for (offset, value) in [
            (16, u64::from(active)),
            (80, field(&s.parameters, 112, 20)),
            (144, original_active.abs_diff(u64::from(active))),
        ] {
            let weighted = value.wrapping_mul(delta);
            let cumulative = weighted
                .checked_add(field(&sample, offset, 64))
                .ok_or("LFJ_ORACLE_UINT64_OVERFLOW")?;
            set_field(&mut sample, offset, 64, cumulative);
        }
        lifetime = s.timestamp - created;
        let destination = if lifetime > 120 {
            lifetime = 0;
            created = s.timestamp;
            let length = field(&sample, 0, 16);
            let next = (u64::from(id) % length + 1) as u32;
            set_field(&mut s.parameters, 216, 16, u64::from(next));
            next
        } else {
            id
        };
        set_field(&mut sample, 208, 8, lifetime);
        set_field(&mut sample, 216, 40, created);
        let target = s
            .oracle_samples
            .iter_mut()
            .find(|entry| entry.index == destination)
            .ok_or("LFJ_ORACLE_NEXT_MISSING")?;
        target.data = sample.0;
    }
    Ok(())
}

fn reference_exact_in(s: &RefState, input: &BigUint, zero: bool) -> Result<Quote, &'static str> {
    if input.is_zero() {
        return Err("LFJ_INPUT_UINT128");
    }
    let mut n = s.clone();
    n.parameters = reference_parameters(&n);
    let mut active = field(&n.parameters, 232, 24) as u32;
    let reference_active = field(&n.parameters, 152, 24) as u32;
    let mut left = input.clone();
    let mut out = BigUint::zero();
    let mut steps = 0;
    let mut fills = 0;
    loop {
        steps += 1;
        if steps > n.max_steps {
            return Err("LFJ_MAX_STEPS");
        }
        if let Some(i) = n.bins.iter().position(|b| b.id == active) {
            let available = if zero {
                n.bins[i].y.clone()
            } else {
                n.bins[i].x.clone()
            };
            if !available.is_zero() {
                let f = fee(&n.parameters, active, reference_active, n.step);
                if f >= BigUint::from(PRECISION) {
                    return Err("LFJ_MAX_FEE");
                }
                let delta = u64::from(active).abs_diff(u64::from(reference_active));
                let volatility = (field(&n.parameters, 132, 20) + delta * u64::from(SCALE))
                    .min(field(&n.parameters, 92, 20));
                set_field(&mut n.parameters, 112, 20, volatility);
                let p = price(active, n.step);
                let max_net = if zero {
                    ceil(&(&available * (BigUint::one() << 128usize)), &p)
                } else {
                    ceil(&(&available * &p), &(BigUint::one() << 128usize))
                };
                let max_fee = ceil(&(&max_net * &f), &(BigUint::from(PRECISION) - &f));
                let max_input = &max_net + &max_fee;
                let (spent, got, total_fee) = if left >= max_input {
                    (max_input, available, max_fee)
                } else {
                    let charge = ceil(&(&left * &f), &BigUint::from(PRECISION));
                    let net = &left - &charge;
                    let got = if zero {
                        (&net * &p) >> 128usize
                    } else {
                        (&net << 128usize) / &p
                    };
                    if got > available {
                        return Err("LFJ_REFERENCE_OUTPUT_OVERFLOW");
                    }
                    (left.clone(), got, charge)
                };
                let protocol = &total_fee * field(&n.parameters, 78, 14) / SCALE;
                fills += 1;
                if zero {
                    n.bins[i].x += &spent - &protocol;
                    n.bins[i].y -= &got;
                    n.protocol0 += &protocol;
                } else {
                    n.bins[i].y += &spent - &protocol;
                    n.bins[i].x -= &got;
                    n.protocol1 += &protocol;
                }
                left -= &spent;
                out += &got;
            }
        }
        if left.is_zero() {
            break;
        }
        let next = if zero {
            n.bins.iter().rev().find(|b| b.id < active)
        } else {
            n.bins.iter().find(|b| b.id > active)
        };
        let Some(next) = next else {
            return Err("LFJ_OUT_OF_LIQUIDITY");
        };
        active = next.id;
    }
    if out.is_zero() {
        return Err("INSUFFICIENT_OUTPUT");
    }
    if zero {
        n.raw0 += input;
        n.raw1 -= &out;
    } else {
        n.raw1 += input;
        n.raw0 -= &out;
    }
    update_oracle(&mut n, active)?;
    set_field(&mut n.parameters, 232, 24, u64::from(active));
    Ok(Quote {
        out,
        input: input.clone(),
        next: n,
        fills,
    })
}
fn reference_exact_out_input(
    s: &RefState,
    target: &BigUint,
    zero: bool,
) -> Result<BigUint, &'static str> {
    if target.is_zero() {
        return Err("LFJ_OUTPUT_UINT128");
    }
    let mut parameters = reference_parameters(s);
    let mut active = field(&parameters, 232, 24) as u32;
    let reference_active = field(&parameters, 152, 24) as u32;
    let mut left = target.clone();
    let mut required = BigUint::zero();
    let mut steps = 0;
    loop {
        steps += 1;
        if steps > s.max_steps {
            return Err("LFJ_MAX_STEPS");
        }
        if let Some(bin) = s.bins.iter().find(|b| b.id == active) {
            let available = if zero { &bin.y } else { &bin.x };
            if !available.is_zero() {
                let take = if available < &left {
                    available.clone()
                } else {
                    left.clone()
                };
                let p = price(active, s.step);
                let net = if zero {
                    ceil(&(&take * (BigUint::one() << 128usize)), &p)
                } else {
                    ceil(&(&take * &p), &(BigUint::one() << 128usize))
                };
                let f = fee(&parameters, active, reference_active, s.step);
                if f >= BigUint::from(PRECISION) {
                    return Err("LFJ_MAX_FEE");
                }
                let delta = u64::from(active).abs_diff(u64::from(reference_active));
                let volatility = (field(&parameters, 132, 20) + delta * u64::from(SCALE))
                    .min(field(&parameters, 92, 20));
                set_field(&mut parameters, 112, 20, volatility);
                let charge = ceil(&(&net * &f), &(BigUint::from(PRECISION) - &f));
                required += &net + &charge;
                left -= &take;
            }
        }
        if left.is_zero() {
            return Ok(required);
        }
        let next = if zero {
            s.bins.iter().rev().find(|b| b.id < active)
        } else {
            s.bins.iter().find(|b| b.id > active)
        };
        let Some(next) = next else {
            return Err("LFJ_OUT_OF_LIQUIDITY");
        };
        active = next.id;
    }
}
fn fixture() -> Pool {
    let f: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/lfj-v21-state.json"
    ))
    .unwrap();
    serde_json::from_value(f["cases"][1]["pool"].clone()).unwrap()
}
fn random_state(r: &mut Rng, base: &Pool) -> (Pool, RefState) {
    let mut p = base.clone();
    let s = p.lfj.as_mut().unwrap();
    s.bin_step = 1 + r.range(100) as u32;
    s.timestamp += r.range(300) + 1;
    let active = if r.range(2) == 0 {
        (1 << 23) - 40 - r.range(120) as u32
    } else {
        (1 << 23) + 40 + r.range(120) as u32
    };
    let offsets = [-5, -3, -1, 0, 2, 5];
    let mut bins = Vec::new();
    for (j, off) in offsets.into_iter().enumerate() {
        let id = (i64::from(active) + off * i64::from(s.bin_step))
            .try_into()
            .unwrap();
        let x = if j == 1 && r.range(4) == 0 {
            0
        } else {
            500_000 + r.range(4_000_000) as u128
        };
        let y = if j == 4 && r.range(5) == 0 {
            0
        } else {
            500_000 + r.range(4_000_000) as u128
        };
        bins.push(LfjBin {
            id,
            reserve0: Amount(x.into()),
            reserve1: Amount(y.into()),
            total_shares: Amount(1_000_000u128.into()),
        });
    }
    s.bins = bins.clone();
    let protocol0 = 1 + r.range(20_000) as u128;
    let protocol1 = 1 + r.range(20_000) as u128;
    s.protocol_fees0 = Amount(protocol0.into());
    s.protocol_fees1 = Amount(protocol1.into());
    s.raw_reserve0 = Amount(bins.iter().map(|b| b.reserve0.0.clone()).sum::<BigUint>() + protocol0);
    s.raw_reserve1 = Amount(bins.iter().map(|b| b.reserve1.0.clone()).sum::<BigUint>() + protocol1);
    set_field(&mut s.parameters, 232, 24, u64::from(active));
    let reference_offset = 1 + r.range(120) as u32;
    let reference_active = if r.range(2) == 0 {
        active.saturating_sub(reference_offset)
    } else {
        active.saturating_add(reference_offset)
    };
    set_field(&mut s.parameters, 152, 24, u64::from(reference_active));
    set_field(&mut s.parameters, 0, 16, 1 + r.range(10_000));
    let decay_start = 1 + r.range(30);
    let decay_end = decay_start + 30 + r.range(90);
    set_field(&mut s.parameters, 16, 12, decay_start);
    set_field(&mut s.parameters, 28, 12, decay_end);
    let max_volatility = 50_000 + r.range(150_000);
    set_field(&mut s.parameters, 92, 20, max_volatility);
    set_field(&mut s.parameters, 112, 20, r.range(max_volatility + 1));
    let cumulative = if r.range(3) == 0 {
        max_volatility
    } else {
        r.range(max_volatility + 1)
    };
    set_field(&mut s.parameters, 132, 20, cumulative);
    set_field(&mut s.parameters, 54, 24, 1 + r.range(10_000));
    set_field(&mut s.parameters, 78, 14, r.range(2_501));
    let phase = r.range(3);
    let elapsed = match phase {
        0 => r.range(decay_start),
        1 => decay_start + r.range(decay_end - decay_start),
        _ => decay_end + 1 + r.range(80),
    };
    set_field(
        &mut s.parameters,
        176,
        40,
        s.timestamp.saturating_sub(elapsed),
    );
    // Use a two-slot enabled oracle often enough to exercise decay and
    // cumulative updates, while retaining disabled-oracle samples as well.
    if r.range(3) != 0 {
        set_field(&mut s.parameters, 216, 16, 1);
        let lifetime = r.range(100);
        let created = s.timestamp.saturating_sub(lifetime + 1 + r.range(180));
        let mut sample1 = Amount::zero();
        let mut sample2 = Amount::zero();
        for sample in [&mut sample1, &mut sample2] {
            set_field(sample, 0, 16, 2);
            set_field(sample, 16, 64, r.range(1_000_000));
            set_field(sample, 80, 64, r.range(1_000_000));
            set_field(sample, 144, 64, r.range(1_000_000));
            set_field(sample, 208, 8, lifetime);
            set_field(sample, 216, 40, created);
        }
        s.oracle_samples = vec![
            LfjOracle {
                index: 1,
                data: sample1,
            },
            LfjOracle {
                index: 2,
                data: sample2,
            },
        ];
    }
    let rs = RefState {
        parameters: s.parameters.clone(),
        step: s.bin_step,
        bins: bins
            .into_iter()
            .map(|b| RefBin {
                id: b.id,
                x: b.reserve0.0,
                y: b.reserve1.0,
            })
            .collect(),
        raw0: s.raw_reserve0.0.clone(),
        raw1: s.raw_reserve1.0.clone(),
        protocol0: BigUint::from(protocol0),
        protocol1: BigUint::from(protocol1),
        max_steps: s.max_steps,
        timestamp: s.timestamp,
        oracle_samples: s
            .oracle_samples
            .iter()
            .map(|sample| RefOracle {
                index: sample.index,
                data: sample.data.0.clone(),
            })
            .collect(),
    };
    (p, rs)
}

fn assert_lfj_state(actual: &LfjState, expected: &RefState) {
    assert_eq!(actual.bin_step, expected.step);
    assert_eq!(actual.timestamp, expected.timestamp);
    assert_eq!(actual.parameters.0, expected.parameters.0);
    assert_eq!(actual.raw_reserve0.0, expected.raw0);
    assert_eq!(actual.raw_reserve1.0, expected.raw1);
    assert_eq!(actual.protocol_fees0.0, expected.protocol0);
    assert_eq!(actual.protocol_fees1.0, expected.protocol1);
    assert_eq!(actual.max_steps, expected.max_steps);
    assert_eq!(actual.bins.len(), expected.bins.len());
    for (got, want) in actual.bins.iter().zip(&expected.bins) {
        assert_eq!(got.id, want.id);
        assert_eq!(got.reserve0.0, want.x);
        assert_eq!(got.reserve1.0, want.y);
    }
    assert_eq!(actual.oracle_samples.len(), expected.oracle_samples.len());
    for (got, want) in actual.oracle_samples.iter().zip(&expected.oracle_samples) {
        assert_eq!(got.index, want.index);
        assert_eq!(got.data.0, want.data);
    }
}

fn full_input(s: &RefState, zero: bool) -> BigUint {
    reference_exact_out_input(s, &max_output(s, zero), zero).unwrap()
}

fn max_output(s: &RefState, zero: bool) -> BigUint {
    let active = field(&s.parameters, 232, 24) as u32;
    s.bins
        .iter()
        .filter(|b| if zero { b.id <= active } else { b.id >= active })
        .map(|b| if zero { b.y.clone() } else { b.x.clone() })
        .sum()
}

fn assert_lfj_exact_out(pool: &Pool, s: &RefState, target: BigUint, zero: bool) {
    let required = reference_exact_out_input(s, &target, zero).unwrap();
    let actual = quote_exact_out(pool, &Amount(target.clone()), zero).unwrap();
    assert_eq!(actual.amount_in.0, required);
    let forward = reference_exact_in(s, &required, zero).unwrap();
    assert!(forward.out >= target);
    if !required.is_zero() {
        match reference_exact_in(s, &(&required - 1u8), zero) {
            Ok(previous) => assert!(previous.out < target),
            Err(code) => assert_eq!(code, "LFJ_INPUT_UINT128"),
        }
    }
    assert_lfj_state(actual.next_pool.lfj.as_ref().unwrap(), &forward.next);
}

#[test]
fn lfj_random_multibin_exact_in_out_and_sequences() {
    let base = fixture();
    let mut r = Rng(0x51f15eed);
    let mut success = [0usize; 2];
    let mut crossed = 0;
    let mut exact_out = [0usize; 2];
    let mut same_sequences = [0usize; 2];
    let mut reverse_sequences = [0usize; 2];
    let mut below = 0;
    let mut above = 0;
    let mut rejected = 0;
    let mut zero_rejected = 0;
    let mut step_rejected = 0;
    let mut target_rejected = 0;
    let mut illegal_rejected = 0;
    let mut overflow_rejected = 0;
    let mut phase_counts = [0usize; 3];
    let mut boundary_counts = [0usize; 6];
    let mut volatility_capped = 0usize;
    let mut nonzero_reference_offset = 0usize;
    let mut exact_minus = [0usize; 2];
    let mut exact_exhausted = [0usize; 2];
    let mut exact_plus_rejected = [0usize; 2];
    let mut error_counts: std::collections::BTreeMap<&'static str, usize> =
        std::collections::BTreeMap::new();
    let mut random_target_success = [0usize; 2];
    let mut max_target_success = [0usize; 2];
    let mut max_minus_success = [0usize; 2];
    let mut max_plus_rejected = [0usize; 2];
    for zero in [true, false] {
        for _ in 0..10 {
            let (bad, rs_bad) = random_state(&mut r, &base);
            let expected = reference_exact_in(&rs_bad, &BigUint::zero(), zero);
            let actual = lfj::quote_exact_in(&bad, &Amount::zero(), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    zero_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected zero rejection"),
            }
        }
    }
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..20 {
            let (p, rs) = random_state(&mut r, &base);
            let full = full_input(&rs, zero);
            assert!(full > BigUint::one());
            for is_minus in [true, false] {
                let target = if is_minus { &full - 1u8 } else { full.clone() };
                let expected = reference_exact_in(&rs, &target, zero);
                let actual = lfj::quote_exact_in(&p, &Amount(target.clone()), zero);
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(actual.amount_out.0, expected.out);
                        assert_eq!(actual.consumed_in.0, expected.input);
                        assert_lfj_state(actual.next_pool.lfj.as_ref().unwrap(), &expected.next);
                        if !is_minus {
                            exact_exhausted[d] += 1;
                        } else {
                            exact_minus[d] += 1;
                        }
                    }
                    (Err(code), Err(actual)) => {
                        assert_eq!(actual.0, code);
                    }
                    (Err(code), Ok(_)) => panic!("expected {code}"),
                    (Ok(_), Err(error)) => panic!("unexpected {error}"),
                }
            }
            let plus = &full + 1u8;
            let expected = reference_exact_in(&rs, &plus, zero);
            let actual = lfj::quote_exact_in(&p, &Amount(plus), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    assert_eq!(code, "LFJ_OUT_OF_LIQUIDITY");
                    exact_plus_rejected[d] += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
                (Ok(_), Ok(_)) => panic!("expected exhaustion +1 rejection"),
            }
        }
    }
    for (kind, offset) in [(0usize, -1i64), (1, 0), (2, 1), (3, -1), (4, 0), (5, 1)] {
        let threshold = if kind < 3 { 16 } else { 28 };
        for zero in [true, false] {
            for _ in 0..10 {
                let (mut p, mut rs) = random_state(&mut r, &base);
                let elapsed = (field(&rs.parameters, threshold, 12) as i64 + offset) as u64;
                let created = rs.timestamp.saturating_sub(elapsed);
                set_field(&mut rs.parameters, 176, 40, created);
                p.lfj.as_mut().unwrap().parameters = rs.parameters.clone();
                let expected = reference_exact_in(&rs, &BigUint::from(1_000u64), zero);
                let actual = lfj::quote_exact_in(&p, &Amount(1_000u64.into()), zero);
                match (expected, actual) {
                    (Ok(expected), Ok(actual)) => {
                        assert_eq!(actual.amount_out.0, expected.out);
                        assert_lfj_state(actual.next_pool.lfj.as_ref().unwrap(), &expected.next);
                    }
                    (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                    (Err(code), Ok(_)) => panic!("expected {code}"),
                    (Ok(_), Err(error)) => panic!("unexpected {error}"),
                }
                boundary_counts[kind] += 1;
            }
        }
    }
    for (d, zero) in [true, false].into_iter().enumerate() {
        for _ in 0..20 {
            let (p, rs) = random_state(&mut r, &base);
            let max = max_output(&rs, zero);
            assert!(max > BigUint::one());
            assert_lfj_exact_out(&p, &rs, &max - 1u8, zero);
            max_minus_success[d] += 1;
            assert_lfj_exact_out(&p, &rs, max.clone(), zero);
            max_target_success[d] += 1;
            let too_much = &max + 1u8;
            let expected = reference_exact_out_input(&rs, &too_much, zero);
            let actual = quote_exact_out(&p, &Amount(too_much), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    assert_eq!(code, "LFJ_OUT_OF_LIQUIDITY");
                    max_plus_rejected[d] += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(error)) => panic!("unexpected {error}"),
                (Ok(_), Ok(_)) => panic!("expected max+1 rejection"),
            }
            let random_target = BigUint::from(1 + r.range(max.to_u64().unwrap()));
            assert_lfj_exact_out(&p, &rs, random_target, zero);
            random_target_success[d] += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let (mut bad, _) = random_state(&mut r, &base);
            bad.lfj.as_mut().unwrap().bin_step = 0;
            // Independent state validation rejects a zero bin step before
            // entering the swap traversal.
            let expected = "LFJ_STATE_IDENTITY";
            let actual = lfj::quote_exact_in(&bad, &Amount(1u64.into()), zero);
            assert_eq!(actual.unwrap_err().0, expected);
            rejected += 1;
            illegal_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let (bad, _) = random_state(&mut r, &base);
            let wide = Amount(BigUint::one() << 128usize);
            let expected = "LFJ_INPUT_UINT128";
            let actual = lfj::quote_exact_in(&bad, &wide, zero);
            assert_eq!(actual.unwrap_err().0, expected);
            rejected += 1;
            overflow_rejected += 1;
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let (bad, rs_bad) = random_state(&mut r, &base);
            let max_out: BigUint = rs_bad
                .bins
                .iter()
                .map(|b| if zero { &b.y } else { &b.x })
                .sum::<BigUint>()
                + 1u8;
            let expected = reference_exact_out_input(&rs_bad, &max_out, zero);
            let actual = quote_exact_out(&bad, &Amount(max_out), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    target_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected LFJ max target rejection"),
            }
        }
    }
    for zero in [true, false] {
        for _ in 0..10 {
            let (mut bad, mut rs_bad) = random_state(&mut r, &base);
            bad.lfj.as_mut().unwrap().max_steps = 1;
            rs_bad.max_steps = 1;
            let expected = reference_exact_in(&rs_bad, &BigUint::from(100_000_000u64), zero);
            let actual = lfj::quote_exact_in(&bad, &Amount(100_000_000u64.into()), zero);
            match (expected, actual) {
                (Err(code), Err(actual)) => {
                    assert_eq!(actual.0, code);
                    rejected += 1;
                    step_rejected += 1;
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
                (Ok(_), Ok(_)) => panic!("expected LFJ_MAX_STEPS"),
            }
        }
    }
    for i in 0..260 {
        for (d, zero) in [true, false].into_iter().enumerate() {
            let (mut p, mut rs) = random_state(&mut r, &base);
            // Keep a few large-reserve cases so one-unit fee rounding at
            // 1e18 precision is observable in the charged fee and output.
            if i % 20 == 0 {
                let large = BigUint::from(2_000_000_000_000_000_000u128);
                let mut total = BigUint::zero();
                for (bin, reference) in p
                    .lfj
                    .as_mut()
                    .unwrap()
                    .bins
                    .iter_mut()
                    .zip(rs.bins.iter_mut())
                {
                    bin.reserve0 = Amount(large.clone());
                    bin.reserve1 = Amount(large.clone());
                    reference.x = large.clone();
                    reference.y = large.clone();
                    total += &large;
                }
                let protocol0 = p.lfj.as_ref().unwrap().protocol_fees0.0.clone();
                let protocol1 = p.lfj.as_ref().unwrap().protocol_fees1.0.clone();
                p.lfj.as_mut().unwrap().raw_reserve0 = Amount(total.clone() + &protocol0);
                p.lfj.as_mut().unwrap().raw_reserve1 = Amount(total.clone() + &protocol1);
                rs.raw0 = total.clone() + protocol0;
                rs.raw1 = total + protocol1;
            }
            if field(&rs.parameters, 232, 24) < (1 << 23) {
                below += 1;
            } else {
                above += 1;
            }
            let elapsed = rs.timestamp - field(&rs.parameters, 176, 40);
            let filter = field(&rs.parameters, 16, 12);
            let decay = field(&rs.parameters, 28, 12);
            if field(&rs.parameters, 132, 20) == field(&rs.parameters, 92, 20) {
                volatility_capped += 1;
            }
            if field(&rs.parameters, 152, 24) != field(&rs.parameters, 232, 24) {
                nonzero_reference_offset += 1;
            }
            phase_counts[if elapsed < filter {
                0
            } else if elapsed < decay {
                1
            } else {
                2
            }] += 1;
            let input = if i % 20 == 0 {
                BigUint::from(
                    1_000_000_000_000_000_000u128 + u128::from(r.range(500_000_000_000_000_000)),
                )
            } else if i % 10 == 0 {
                BigUint::one()
            } else {
                BigUint::from(10_000 + r.range(5_000_000))
            };
            let expected = reference_exact_in(&rs, &input, zero);
            let actual = lfj::quote_exact_in(&p, &Amount(input.clone()), zero);
            match (expected, actual) {
                (Ok(e), Ok(q)) => {
                    assert_eq!(q.amount_out.0, e.out);
                    assert_eq!(q.consumed_in.0, e.input);
                    assert_lfj_state(q.next_pool.lfj.as_ref().unwrap(), &e.next);
                    success[d] += 1;
                    crossed += usize::from(e.fills >= 2);
                    let target = Amount(e.out.clone());
                    let expected_input = reference_exact_out_input(&rs, &target.0, zero).unwrap();
                    let eo = quote_exact_out(&p, &target, zero).unwrap();
                    assert_eq!(eo.amount_in.0, expected_input);
                    let f = reference_exact_in(&rs, &eo.amount_in.0, zero).unwrap();
                    assert!(f.out >= target.0);
                    if eo.amount_in.0 > BigUint::zero() {
                        let prev = reference_exact_in(&rs, &(&eo.amount_in.0 - 1u8), zero);
                        match prev {
                            Ok(x) => assert!(x.out < target.0),
                            Err(code) => assert_eq!(code, "LFJ_INPUT_UINT128"),
                        }
                    }
                    let eo_state = eo.next_pool.lfj.as_ref().unwrap();
                    assert_lfj_state(eo_state, &f.next);
                    exact_out[d] += 1;
                    if same_sequences[d] < 100 {
                        let second = BigUint::from(1_000 + r.range(1_000_000));
                        let ref2 = reference_exact_in(&e.next, &second, zero);
                        let actual2 = lfj::quote_exact_in(&q.next_pool, &Amount(second), zero);
                        match (ref2, actual2) {
                            (Ok(r2), Ok(a2)) => {
                                assert_eq!(a2.amount_out.0, r2.out);
                                assert_eq!(a2.consumed_in.0, r2.input);
                                assert_lfj_state(a2.next_pool.lfj.as_ref().unwrap(), &r2.next);
                                same_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected second {code}"),
                            (Ok(_), Err(e)) => panic!("unexpected second {e}"),
                        }
                    }
                    if reverse_sequences[d] < 50 {
                        let second = BigUint::from(1_000 + r.range(1_000_000));
                        let ref2 = reference_exact_in(&e.next, &second, !zero);
                        let actual2 = lfj::quote_exact_in(&q.next_pool, &Amount(second), !zero);
                        match (ref2, actual2) {
                            (Ok(r2), Ok(a2)) => {
                                assert_eq!(a2.amount_out.0, r2.out);
                                assert_eq!(a2.consumed_in.0, r2.input);
                                assert_lfj_state(a2.next_pool.lfj.as_ref().unwrap(), &r2.next);
                                reverse_sequences[d] += 1;
                            }
                            (Err(code), Err(actual)) => assert_eq!(actual.0, code),
                            (Err(code), Ok(_)) => panic!("expected reverse second {code}"),
                            (Ok(_), Err(e)) => panic!("unexpected reverse second {e}"),
                        }
                    }
                }
                (Err(code), Err(actual)) => {
                    *error_counts.entry(code).or_default() += 1;
                    assert_eq!(actual.0, code)
                }
                (Err(code), Ok(_)) => panic!("expected {code}"),
                (Ok(_), Err(e)) => panic!("unexpected {e}"),
            }
        }
    }
    println!("LFJ exact-in={success:?} exact-out={exact_out:?} crossed_bins={crossed} exact_minus={exact_minus:?} exact_exhausted={exact_exhausted:?} exact_plus_rejected={exact_plus_rejected:?} same_sequences={same_sequences:?} reverse_sequences={reverse_sequences:?} random_targets={random_target_success:?} max_targets={max_target_success:?} max_minus={max_minus_success:?} max_plus_rejected={max_plus_rejected:?} phases={phase_counts:?} boundaries={boundary_counts:?} volatility_capped={volatility_capped} nonzero_reference_offset={nonzero_reference_offset} rejected={rejected} zero={zero_rejected} step={step_rejected} target={target_rejected} illegal={illegal_rejected} overflow={overflow_rejected} errors={error_counts:?} below={below} above={above}");
    assert!(success.into_iter().all(|n| n >= 200));
    assert!(exact_out.into_iter().all(|n| n >= 200));
    assert!(crossed >= 100);
    assert!(exact_minus.into_iter().all(|n| n >= 20));
    assert!(exact_exhausted.into_iter().all(|n| n >= 20));
    assert!(exact_plus_rejected.into_iter().all(|n| n >= 20));
    assert!(same_sequences.into_iter().all(|n| n >= 100));
    assert!(reverse_sequences.into_iter().all(|n| n >= 50));
    assert!(random_target_success.into_iter().all(|n| n >= 20));
    assert!(max_target_success.into_iter().all(|n| n >= 20));
    assert!(max_minus_success.into_iter().all(|n| n >= 20));
    assert!(max_plus_rejected.into_iter().all(|n| n >= 20));
    assert!(phase_counts.into_iter().all(|n| n >= 30));
    assert!(boundary_counts.into_iter().all(|n| n >= 10));
    assert!(volatility_capped >= 30);
    assert!(nonzero_reference_offset >= 30);
    assert!(rejected >= 10);
    assert!(zero_rejected >= 10 && step_rejected >= 10);
    assert!(target_rejected >= 10);
    assert!(illegal_rejected >= 10 && overflow_rejected >= 10);
    assert!(below >= 10 && above >= 10);
}

#[test]
fn lfj_arbitrary_exact_out_targets_use_log_capacity_and_minimal_inputs() {
    let base = fixture();
    let mut rng = Rng(0x6d21_90af);
    let mut successes = [0usize; 2];
    let mut unreachable = [0usize; 2];
    let rejected = [0usize; 2];
    let mut errors = std::collections::BTreeMap::<&'static str, usize>::new();
    for (direction, zero) in [true, false].into_iter().enumerate() {
        for _state_index in 0..50 {
            let (pool, reference_state) = random_state(&mut rng, &base);
            let maximum = max_output(&reference_state, zero);
            assert!(maximum > BigUint::from(2u8));
            let bits = maximum.bits() as u64;
            let exponent = rng.range(bits) as usize;
            let base_target = (BigUint::one() << exponent).min(maximum.clone());
            let span = (&maximum - &base_target + 1u8).min(base_target.clone());
            let logarithmic = &base_target + BigUint::from(rng.range(span.to_u64().unwrap()));
            let targets = [
                BigUint::one(),
                BigUint::from(2u8),
                logarithmic,
                maximum.clone(),
                &maximum + 1u8,
            ];
            for target in targets {
                let expected = reference_exact_out_input(&reference_state, &target, zero);
                let actual = quote_exact_out(&pool, &Amount(target.clone()), zero);
                match (expected, actual) {
                    (Ok(required), Ok(actual)) => {
                        assert_eq!(
                            actual.amount_in.0,
                            required,
                            "LFJ input mismatch target={target} zero_for_one={zero} actual={} reference={required}",
                            actual.amount_in.0
                        );
                        let forward = reference_exact_in(&reference_state, &required, zero)
                            .expect("exact-out input must be usable by exact-in");
                        assert_eq!(actual.amount_out.0, forward.out);
                        assert!(actual.amount_out.0 >= target);
                        assert!(forward.out >= target);
                        let forward_actual =
                            lfj::quote_exact_in(&pool, &Amount(required.clone()), zero)
                                .expect("production exact-in must accept exact-out input");
                        assert_eq!(forward_actual.amount_out.0, forward.out);
                        assert_eq!(forward_actual.consumed_in.0, forward.input);
                        assert_lfj_state(
                            forward_actual.next_pool.lfj.as_ref().unwrap(),
                            &forward.next,
                        );
                        if required > BigUint::one() {
                            match (
                                reference_exact_in(&reference_state, &(&required - 1u8), zero),
                                lfj::quote_exact_in(
                                    &pool,
                                    &Amount(&required - 1u8),
                                    zero,
                                ),
                            ) {
                                (Ok(reference_previous), Ok(production_previous)) => {
                                    assert!(reference_previous.out < target);
                                    assert_eq!(production_previous.amount_out.0, reference_previous.out);
                                    assert_lfj_state(
                                        production_previous.next_pool.lfj.as_ref().unwrap(),
                                        &reference_previous.next,
                                    );
                                }
                                (Err(reference_error), Err(production_error)) => {
                                    assert_eq!(reference_error, production_error.0);
                                    assert!(matches!(
                                        reference_error,
                                        "INSUFFICIENT_OUTPUT" | "LFJ_INPUT_UINT128"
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
                        assert_lfj_state(actual.next_pool.lfj.as_ref().unwrap(), &forward.next);
                        successes[direction] += 1;
                    }
                    (Err(expected), Err(actual)) => {
                        assert_eq!(target, &maximum + 1u8, "reachable target was rejected");
                        assert_eq!(actual.0, expected);
                        *errors.entry(expected).or_default() += 1;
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
            "lfj direction zero_for_one={zero} success={} unreachable={} rejected={} errors={errors:?}",
            successes[direction],
            unreachable[direction],
            rejected[direction]
        );
    }
}
