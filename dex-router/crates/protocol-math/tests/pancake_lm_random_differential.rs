#![allow(clippy::too_many_arguments)]
use num_bigint::{BigInt as I, BigUint as N};
use num_traits::{One, ToPrimitive, Zero};
use serde_json::Value;
use std::{collections::BTreeSet, sync::Once};
use xone_domain::pancake_bsc_lm::PancakeBscLmState;
use xone_domain::pancake_lm::{
    PancakeLedgerTick, PancakeLmState, PancakeLmTick, PancakeObservation,
};
use xone_domain::v3::{V3BitmapWord, V3Tick};
use xone_domain::{err, Amount, Pool, Result};
use xone_protocol_math::{pancake_bsc_lm, pancake_lm, v3, Swap};

#[path = "pancake_lm_random_differential/fixtures.rs"]
mod fixtures;
#[path = "pancake_lm_random_differential/model.rs"]
mod model;
#[path = "pancake_lm_random_differential/rejections.rs"]
mod rejections;

static FIXTURES: Once = Once::new();
fn fixtures() {
    FIXTURES.call_once(fixtures::verify);
}

fn ledger(p: &Pool) -> &PancakeLmState {
    if let Some(s) = &p.pancake_lm {
        s
    } else {
        &p.pancake_bsc_lm.as_ref().unwrap().ledger
    }
}
fn ledger_mut(p: &mut Pool) -> &mut PancakeLmState {
    if p.pancake_lm.is_some() {
        p.pancake_lm.as_mut().unwrap()
    } else {
        &mut p.pancake_bsc_lm.as_mut().unwrap().ledger
    }
}

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0
    }
    fn draw(&mut self, n: u64) -> u64 {
        if n == 0 {
            0
        } else {
            self.next() % n
        }
    }
    fn bit(&mut self) -> bool {
        self.next() & 1 != 0
    }

    fn bits(&mut self, bits: usize) -> N {
        let mut out = N::zero();
        let mut left = bits;
        let mut shift = 0usize;
        while left != 0 {
            let take = left.min(64);
            let word = if take == 64 {
                self.next()
            } else {
                self.next() & ((1u64 << take) - 1)
            };
            out += N::from(word) << shift;
            shift += take;
            left -= take;
        }
        out
    }

    fn log_amount(&mut self, max: &N) -> N {
        if max.is_zero() {
            return N::zero();
        }
        let bits = max.bits() as usize;
        let exp = self.draw((bits + 1) as u64) as usize;
        let base = N::one() << exp.min(bits.saturating_sub(1));
        if base >= *max {
            max.clone()
        } else {
            base.clone() + self.bits((max - &base).bits() as usize) % (max - &base + N::one())
        }
    }

    fn log_uniform(&mut self, max: &N) -> N {
        if max.is_zero() {
            return N::zero();
        }
        if *max == N::one() {
            return N::one();
        }
        let bits = max.bits() as usize;
        let exp = self.draw(bits as u64) as usize;
        let base = N::one() << exp;
        let span = base.clone().min(max - &base + N::one());
        base + self.bits(span.bits() as usize) % span
    }
}

fn actual(p: &Pool, amount: &Amount, zero: bool, out: bool) -> Result<Swap> {
    if p.pancake_bsc_lm.is_some() {
        if out {
            pancake_bsc_lm::quote_exact_out(p, amount, zero)
        } else {
            pancake_bsc_lm::quote_exact_in(p, amount, zero)
        }
    } else if out {
        pancake_lm::quote_exact_out(p, amount, zero)
    } else {
        pancake_lm::quote_exact_in(p, amount, zero)
    }
}
fn reference(p: &Pool, amount: &Amount, zero: bool, out: bool) -> Result<Swap> {
    model::reference(p, amount, zero, out)
}

fn thin_v3(p: &Pool) -> Pool {
    let mut thin = p.clone();
    let s = ledger(p);
    thin.pancake_lm = None;
    thin.pancake_bsc_lm = None;
    thin.protocol = "pancake-v3".into();
    thin.adapter_version = "pancake-v3/core-1".into();
    thin.v3 = Some(s.core.clone());
    thin
}

fn trace_count(p: &Pool, amount: &Amount, zero: bool, out: bool) -> usize {
    let thin = thin_v3(p);
    let traces = if out {
        v3::quote_exact_out_with_trace(&thin, amount, zero)
            .unwrap()
            .1
    } else {
        v3::quote_exact_in_with_trace(&thin, amount, zero)
            .unwrap()
            .1
    };
    traces.iter().filter(|t| t.crossed_tick.is_some()).count()
}

fn first_diff(a: &Value, b: &Value, path: &str) -> Option<String> {
    if a == b {
        return None;
    }
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for k in x.keys().chain(y.keys()) {
                let p = format!("{path}.{k}");
                if let Some(d) = first_diff(
                    x.get(k).unwrap_or(&Value::Null),
                    y.get(k).unwrap_or(&Value::Null),
                    &p,
                ) {
                    return Some(d);
                }
            }
            Some(path.into())
        }
        (Value::Array(x), Value::Array(y)) => {
            for i in 0..x.len().max(y.len()) {
                let p = format!("{path}[{i}]");
                if let Some(d) = first_diff(
                    x.get(i).unwrap_or(&Value::Null),
                    y.get(i).unwrap_or(&Value::Null),
                    &p,
                ) {
                    return Some(d);
                }
            }
            Some(path.into())
        }
        _ => Some(format!("{path}: {a} != {b}")),
    }
}
fn compare(p: &Pool, amount: &Amount, zero: bool, out: bool) -> Result<Swap> {
    p.validate()
        .unwrap_or_else(|e| panic!("random state invalid before compare: {e}"));
    let (r, a) = (
        reference(p, amount, zero, out),
        actual(p, amount, zero, out),
    );
    match (r, a) {
        (Ok(x), Ok(y)) => {
            let vx = serde_json::to_value(&x).unwrap();
            let vy = serde_json::to_value(&y).unwrap();
            if let Some(d) = first_diff(&vx, &vy, "swap") {
                panic!("differential mismatch {d}")
            }
            Ok(x)
        }
        (Err(x), Err(y)) => {
            assert_eq!(x, y, "error mismatch");
            Err(x)
        }
        (x, y) => panic!("single-sided result ref={x:?} actual={y:?}"),
    }
}

fn price(tick: i32) -> N {
    xone_domain::v3::sqrt_ratio_at_tick(tick).unwrap()
}
fn maximum(p: &Pool, zero: bool, out: bool) -> N {
    // Search the largest atom amount that the independent model can execute
    // before it reaches the uninitialized outer bitmap word.
    let mut lo = N::zero();
    let mut hi = N::from(1_000_000_000_000_000u64);
    while lo < hi {
        let mid = (&lo + &hi + N::one()) >> 1usize;
        let ok = match reference(p, &Amount(mid.clone()), zero, out) {
            Ok(_) => true,
            Err(error) => {
                assert!(!error.0.is_empty());
                false
            }
        };
        if ok {
            lo = mid
        } else {
            hi = mid - N::one()
        }
    }
    lo
}

fn compare_fast(p: &Pool, amount: &Amount, zero: bool, out: bool) -> Result<Swap> {
    let expected = reference(p, amount, zero, out);
    let actual = actual(p, amount, zero, out);
    match (expected, actual) {
        (Ok(expected), Ok(actual)) => {
            assert_eq!(actual.amount_out, expected.amount_out);
            assert_eq!(actual.consumed_in, expected.consumed_in);
            assert_eq!(actual.next_pool, expected.next_pool);
            Ok(expected)
        }
        (Err(expected), Err(actual)) => {
            assert_eq!(actual.0, expected.0);
            Err(expected)
        }
        (expected, actual) => {
            panic!("Pancake LM reference/production mismatch {expected:?} {actual:?}")
        }
    }
}

fn generate(r: &mut Rng, bsc: bool) -> Pool {
    let mut p = fixtures::template(bsc);
    let fee = [100u32, 500, 2500, 10000][r.draw(4) as usize];
    p.fee_numerator = fee as u64;
    let s = ledger_mut(&mut p);
    s.master_chef.pool_fee = fee;
    let spacing = [1, 10, 60, 200][r.draw(4) as usize];
    let current = ((r.draw(9) as i32) - 4) * spacing;
    let positions = 2 + r.draw(4) as usize;
    let mut entries: Vec<(i32, N, i128)> = Vec::with_capacity(positions * 2);
    let mut lm_entries: Vec<(i32, N, i128)> = Vec::with_capacity(positions * 2);
    for i in 0..positions {
        let distance = (i as i32 + 1) * spacing * (1 + r.draw(3) as i32);
        let lower = current - distance - spacing;
        let upper = current + distance + spacing;
        let gross = N::from(1u64) << (8 + r.draw(24) as usize);
        entries.push((lower, gross.clone(), gross.to_i128().unwrap()));
        entries.push((upper, gross.clone(), -gross.to_i128().unwrap()));
        if r.bit() {
            let lm_gross = N::from(1u64) << (8 + r.draw(20) as usize);
            lm_entries.push((lower, lm_gross.clone(), lm_gross.to_i128().unwrap()));
            lm_entries.push((upper, lm_gross.clone(), -lm_gross.to_i128().unwrap()));
        }
    }
    // A gross-positive, net-zero LM slot is essential for exercising the
    // initialized-tick cross path independently of liquidity movement.
    let neutral_tick = current + spacing;
    let neutral_gross = N::from(1u64) << (10 + r.draw(20) as usize);
    let mut ticks = entries.iter().map(|(t, _, _)| *t).collect::<Vec<_>>();
    ticks.push(neutral_tick);
    ticks.sort_unstable();
    ticks.dedup();
    let max_liquidity = ((N::one() << 128usize) - N::one())
        / N::from(
            (xone_domain::v3::MAX_TICK / spacing - xone_domain::v3::MIN_TICK / spacing + 1) as u32,
        );
    let mut core_ticks = Vec::with_capacity(ticks.len());
    let mut ledger_ticks = Vec::with_capacity(ticks.len());
    let mut lm_ticks = Vec::with_capacity(ticks.len());
    let mut total = N::zero();
    let lm_total: N;
    for tick in &ticks {
        let mut gross = N::zero();
        let mut net = 0i128;
        for (t, g, n) in &entries {
            if t == tick {
                gross += g;
                net += n;
            }
        }
        let mut lm_gross = N::zero();
        let mut lm_net = 0i128;
        for (t, g, n) in &lm_entries {
            if t == tick {
                lm_gross += g;
                lm_net += n;
            }
        }
        if *tick == neutral_tick {
            lm_gross = neutral_gross.clone();
            lm_net = 0;
        }
        if gross.is_zero() {
            gross = N::one();
        }
        if gross > max_liquidity {
            gross = max_liquidity.clone();
        }
        if lm_gross > max_liquidity {
            lm_gross = max_liquidity.clone();
        }
        let net_text = net.to_string();
        let lm_net_text = lm_net.to_string();
        core_ticks.push(V3Tick {
            tick: *tick,
            liquidity_gross: Amount(gross.clone()),
            liquidity_net: net_text.clone(),
        });
        ledger_ticks.push(PancakeLedgerTick {
            tick: *tick,
            liquidity_gross: Amount(gross.clone()),
            liquidity_net: net_text,
            fee_growth_outside0: Amount(r.bits(256)),
            fee_growth_outside1: Amount(r.bits(256)),
            tick_cumulative_outside: ((r.bits(55)).to_i64().unwrap_or(0)
                * if r.bit() { 1 } else { -1 })
            .to_string(),
            seconds_per_liquidity_outside_x128: Amount(r.bits(160)),
            seconds_outside: r.next() as u32,
            initialized: true,
        });
        lm_ticks.push(PancakeLmTick {
            tick: *tick,
            liquidity_gross: Amount(lm_gross.clone()),
            liquidity_net: lm_net_text,
            reward_growth_outside: if lm_gross.is_zero() {
                Amount::zero()
            } else {
                Amount(r.bits(256))
            },
        });
        if *tick <= current {
            total += N::from(0u8);
        }
    }
    // The construction uses lower/upper pairs, therefore active liquidity is
    // the sum of all positions. Recompute directly to avoid sign assumptions.
    total = entries
        .iter()
        .filter(|(t, _, _)| *t <= current)
        .map(|(_, _, n)| {
            if *n > 0 {
                N::from(*n as u128)
            } else {
                N::zero()
            }
        })
        .sum();
    lm_total = lm_entries
        .iter()
        .filter(|(t, _, _)| *t <= current)
        .map(|(_, _, n)| {
            if *n > 0 {
                N::from(*n as u128)
            } else {
                N::zero()
            }
        })
        .sum();
    let lm_total = if lm_total.is_zero() {
        N::one()
    } else {
        lm_total
    };
    for tick in &mut lm_ticks {
        if tick.liquidity_gross.0.is_zero() {
            tick.reward_growth_outside = Amount::zero();
        }
    }
    s.core.tick_spacing = spacing;
    s.core.tick = current;
    s.tick = current;
    s.core.sqrt_price_x96 = Amount(price(current));
    s.core.liquidity = Amount(total.clone());
    s.core.ticks = core_ticks;
    s.ticks = ledger_ticks;
    s.lm.ticks = lm_ticks;
    s.lm.liquidity = Amount(lm_total);
    let word = current.div_euclid(spacing).div_euclid(256);
    s.core.tick_words = (word - 1..=word + 1)
        .map(|word_pos| {
            let mut bitmap = Amount::zero();
            for tick in &s.core.ticks {
                let pos = tick.tick.div_euclid(spacing);
                if pos.div_euclid(256) == word_pos {
                    bitmap.0.set_bit(pos.rem_euclid(256) as u64, true);
                }
            }
            V3BitmapWord { word_pos, bitmap }
        })
        .collect();
    s.max_liquidity_per_tick = Amount(max_liquidity);
    s.fee_growth_global0 = Amount(r.bits(256));
    s.fee_growth_global1 = Amount(r.bits(256));
    s.protocol_fees0 = Amount(r.bits(128));
    s.protocol_fees1 = Amount(r.bits(128));
    s.raw_balance0 = Amount((N::one() << 255usize) + r.bits(200));
    s.raw_balance1 = Amount((N::one() << 255usize) + r.bits(200));
    s.lm.reward_growth_global = Amount(r.bits(256));
    s.master_chef.latest_period_cake_per_second =
        Amount(r.log_amount(&((N::one() << 80usize) - N::one()).max(N::one())));
    s.master_chef.pool_alloc_point = Amount(N::from(1 + r.draw(1_000_000)));
    s.master_chef.total_alloc_point = Amount(N::from(1 + r.draw(1_000_000)));
    s.master_chef.view_reward_per_second = Amount(
        &s.master_chef.latest_period_cake_per_second.0 * &s.master_chef.pool_alloc_point.0
            / &s.master_chef.total_alloc_point.0,
    );
    s.master_chef.latest_period_end_time =
        Amount(N::from(1_000_000_000u64 + r.draw(3_000_000_000)));
    s.master_chef.view_end_time = s.master_chef.latest_period_end_time.clone();
    s.fee_protocol = (r.draw(10_001) as u32) | ((r.draw(10_001) as u32) << 16);
    s.core.fee_protocol = s.fee_protocol;
    s.timestamp = 1_000_000_000 + r.draw(3_000_000_000);
    s.block_number = r.next();
    s.block_hash = format!("0x{:064x}", r.next());
    s.derived = false;
    s.lm.last_reward_timestamp = r.next() as u32;
    let cardinality = 1 + r.draw(4) as u32;
    s.observation_cardinality = cardinality;
    s.observation_cardinality_next = cardinality + r.draw((4 - cardinality + 1) as u64) as u32;
    s.observation_index = r.draw(cardinality as u64) as u32;
    for (i, obs) in s.observations.iter_mut().enumerate() {
        if i < cardinality as usize {
            obs.initialized = true;
            obs.block_timestamp = r.next() as u32;
            let signed =
                (r.bits(55).to_i64().unwrap_or(0) % (1i64 << 55)) * if r.bit() { 1 } else { -1 };
            obs.tick_cumulative = signed.to_string();
            obs.seconds_per_liquidity_cumulative_x128 = Amount(r.bits(160));
        } else {
            *obs = PancakeObservation {
                block_timestamp: 0,
                tick_cumulative: "0".into(),
                seconds_per_liquidity_cumulative_x128: Amount::zero(),
                initialized: false,
            };
        }
    }
    if bsc {
        let b = p.pancake_bsc_lm.as_mut().unwrap();
        let count = b.ledger.lm.ticks.len();
        b.flags = (0..count)
            .map(|i| xone_domain::pancake_bsc_lm::PancakeBscLmFlag {
                tick: b.ledger.lm.ticks[i].tick,
                migrated: false,
            })
            .collect();
        for predecessor in &mut b.predecessors {
            predecessor.ticks = b.ledger.lm.ticks.clone();
            if !predecessor.flags.is_empty() {
                predecessor.flags = (0..count)
                    .map(|i| xone_domain::pancake_bsc_lm::PancakeBscLmFlag {
                        tick: b.ledger.lm.ticks[i].tick,
                        migrated: false,
                    })
                    .collect();
            }
        }
        for i in 0..b.flags.len() {
            // Keep the selected predecessor curve numerically equivalent while
            // varying which generation supplies each unvisited slot.
            let local = b.ledger.lm.ticks[i].clone();
            for predecessor in &mut b.predecessors {
                predecessor.ticks[i] = local.clone();
            }
            let pattern = (r.next() & 7) as u8;
            b.flags[i].migrated = pattern & 1 != 0;
            b.predecessors[1].flags[i].migrated = pattern & 2 != 0;
            b.predecessors[2].flags[i].migrated = pattern & 4 != 0;
            if !b.predecessors[1].ticks[i].liquidity_gross.0.is_zero() {
                let selected = if b.predecessors[2].flags[i].migrated {
                    2
                } else {
                    1
                };
                b.predecessors[selected].ticks[i].reward_growth_outside =
                    Amount(N::from(i as u64 + 1));
            }
        }
    }
    p.validate().unwrap_or_else(|e| {
        panic!(
            "generated invalid {e}, lm={:?}",
            ledger(&p)
                .lm
                .ticks
                .iter()
                .map(|t| (
                    &t.tick,
                    &t.liquidity_gross.0,
                    &t.liquidity_net,
                    &t.reward_growth_outside.0
                ))
                .collect::<Vec<_>>()
        )
    });
    p
}

fn set_lm_mode(p: &mut Pool, mode: u8) {
    let s = ledger_mut(p);
    let gross = match mode {
        0 => N::zero(),
        1 => N::from(250_000_000_000u64),
        _ => N::from(500_000_000_000u64),
    };
    for t in &mut s.lm.ticks {
        t.liquidity_gross = Amount(gross.clone());
        t.liquidity_net = "0".into();
        if gross.is_zero() {
            t.reward_growth_outside = Amount::zero();
        }
    }
    s.lm.liquidity = Amount(match mode {
        0 => N::zero(),
        1 => N::from(500_000_000_000u64),
        _ => N::from(1_000_000_000_000u64),
    });
}

fn sync_bsc_lm_ticks(p: &mut Pool) {
    if let Some(b) = p.pancake_bsc_lm.as_mut() {
        for i in 0..b.ledger.lm.ticks.len() {
            let local = b.ledger.lm.ticks[i].clone();
            for predecessor in &mut b.predecessors {
                predecessor.ticks[i] = local.clone();
            }
        }
    }
}

fn set_reward_class(p: &mut Pool, end_class: u8, last_class: u8, r: &mut Rng) {
    let s = ledger_mut(p);
    let now = s.timestamp as u32;
    let end_distance = 1 + r.draw(1_000_000_000) as u32;
    let last_distance = 1 + r.draw(1_000_000_000) as u32;
    let end = match end_class {
        0 => now.wrapping_sub(end_distance),
        1 => now,
        _ => now.wrapping_add(end_distance),
    };
    s.master_chef.latest_period_end_time = Amount(N::from(end));
    s.master_chef.view_end_time = s.master_chef.latest_period_end_time.clone();
    s.lm.last_reward_timestamp = match last_class {
        0 => now.wrapping_sub(last_distance),
        1 => now,
        _ => now.wrapping_add(last_distance),
    };
}

#[test]
fn random_legacy_ledger() {
    fixtures();
    let mut r = Rng(0x72616e646f6d_1);
    for out in [false, true] {
        for zero in [false, true] {
            let mut n = 0;
            let mut crossed_one = 0;
            let mut crossed_two = 0;
            while n < 200 {
                let p = generate(&mut r, false);
                let max = maximum(&p, zero, out);
                let max = max.max(N::one());
                let a = Amount(if r.draw(3) != 0 {
                    max.clone()
                } else {
                    r.log_amount(&max)
                });
                match compare(&p, &a, zero, out) {
                    Ok(_) => {
                        let crossed = trace_count(&p, &a, zero, out);
                        if crossed >= 1 {
                            crossed_one += 1;
                        }
                        if crossed >= 2 {
                            crossed_two += 1;
                        }
                        n += 1;
                    }
                    Err(e) => panic!("unexpected legacy random error {e}"),
                }
            }
            assert!(
                crossed_one >= 80,
                "legacy {out}/{zero} crossed one {crossed_one}"
            );
            assert!(
                crossed_two >= 40,
                "legacy {out}/{zero} crossed two {crossed_two}"
            );
        }
    }
}
#[test]
fn random_bsc_ledger() {
    fixtures();
    let mut r = Rng(0x72616e646f6d_2);
    for out in [false, true] {
        for zero in [false, true] {
            let mut n = 0;
            let mut crossed_one = 0;
            let mut crossed_two = 0;
            let mut attempts = 0usize;
            let mut range_rejections = 0usize;
            while n < 200 {
                attempts += 1;
                assert!(
                    attempts <= 1000,
                    "BSC {out}/{zero} could not produce 200 successes"
                );
                let p = generate(&mut r, true);
                let max = maximum(&p, zero, out);
                let max = max.max(N::one());
                let a = Amount(if r.draw(3) != 0 {
                    max.clone()
                } else {
                    r.log_amount(&max)
                });
                if out && max == N::one() {
                    range_rejections += 1;
                } else {
                    match compare(&p, &a, zero, out) {
                        Ok(_) => {
                            let crossed = trace_count(&p, &a, zero, out);
                            if crossed >= 1 {
                                crossed_one += 1;
                            }
                            if crossed >= 2 {
                                crossed_two += 1;
                            }
                            n += 1;
                        }
                        Err(e) => panic!("unexpected BSC differential error {e}"),
                    }
                }
            }
            assert!(
                crossed_one >= 80,
                "BSC {out}/{zero} crossed one {crossed_one}"
            );
            assert!(
                crossed_two >= 40,
                "BSC {out}/{zero} crossed two {crossed_two}"
            );
            println!("BSC {out}/{zero} attempts={attempts}, range rejections={range_rejections}");
        }
    }
}

#[test]
fn random_quote_state_matches_exact_in_ledger_api() {
    fixtures();
    let mut r = Rng(0x71756f74655f7374);
    let mut samples = 0usize;
    for zero in [false, true] {
        for _ in 0..100 {
            let p = generate(&mut r, false);
            let amount = Amount(maximum(&p, zero, false).max(N::one()));
            let want = reference(&p, &amount, zero, false).unwrap();
            let got = pancake_lm::quote_state(&p, ledger(&p), &amount, zero).unwrap();
            assert_eq!(want.amount_out, got.1);
            assert_eq!(want.next_pool.pancake_lm, Some(got.0));
            samples += 1;
        }
    }
    assert_eq!(samples, 200);
}

#[test]
fn random_reward_time_classes_and_lm_liquidity_modes() {
    fixtures();
    let mut r = Rng(0x726577617264636c);
    let mut reward_samples = 0usize;
    for bsc in [false, true] {
        for end_class in 0..3u8 {
            for last_class in 0..3u8 {
                for _ in 0..30 {
                    let mut p = generate(&mut r, bsc);
                    set_reward_class(&mut p, end_class, last_class, &mut r);
                    if let Err(e) = p.validate() {
                        panic!("reward class invalid: {e}");
                    }
                    let zero = r.bit();
                    let out = r.bit();
                    let max = maximum(&p, zero, out).max(N::one());
                    let amount = Amount(if r.draw(3) != 0 {
                        max.clone()
                    } else {
                        r.log_amount(&max)
                    });
                    match compare(&p, &amount, zero, out) {
                        Ok(_) => {}
                        Err(e) => panic!("reward class quote failed: {e}"),
                    }
                    reward_samples += 1;
                }
            }
        }
    }
    assert_eq!(reward_samples, 540);
    let mut lm_samples = 0usize;
    for bsc in [false, true] {
        for mode in 0..3u8 {
            for zero in [false, true] {
                for out in [false, true] {
                    let mut successes = 0usize;
                    let mut attempts = 0usize;
                    while successes < 10 {
                        attempts += 1;
                        assert!(
                            attempts <= 100,
                            "LM mode {mode} could not produce 10 {out} successes"
                        );
                        let mut p = generate(&mut r, bsc);
                        set_lm_mode(&mut p, mode);
                        sync_bsc_lm_ticks(&mut p);
                        if let Err(e) = p.validate() {
                            panic!("LM mode {mode} invalid: {e}");
                        }
                        let max = maximum(&p, zero, out).max(N::one());
                        if !(out && max == N::one()) {
                            let amount = Amount(if r.draw(3) != 0 {
                                max.clone()
                            } else {
                                r.log_amount(&max)
                            });
                            match compare(&p, &amount, zero, out) {
                                Ok(_) => {}
                                Err(e) => panic!("LM mode {mode} quote failed: {e}"),
                            }
                            successes += 1;
                        }
                    }
                    lm_samples += successes;
                }
            }
        }
    }
    assert_eq!(lm_samples, 240);
}

#[test]
fn random_lm_initialized_gross_with_zero_net_crosses() {
    fixtures();
    let mut r = Rng(0x6e65757472616c74);
    let mut samples = 0usize;
    for zero in [false, true] {
        for out in [false, true] {
            for _ in 0..50 {
                let mut p = generate(&mut r, false);
                let s = ledger_mut(&mut p);
                for tick in &mut s.lm.ticks {
                    tick.liquidity_gross = Amount(N::from(1u64) << 48usize);
                    tick.liquidity_net = "0".into();
                    tick.reward_growth_outside = Amount(r.bits(256));
                }
                if let Err(e) = p.validate() {
                    panic!("neutral LM tick invalid: {e}");
                }
                let max = maximum(&p, zero, out);
                let amount = Amount(max.clone().max(N::one()));
                let crossed = trace_count(&p, &amount, zero, out);
                if crossed < 1 {
                    panic!("neutral LM sample did not cross a tick zero={zero} out={out} max={max} tick={} ticks={:?}", ledger(&p).core.tick, ledger(&p).core.ticks.iter().map(|t| t.tick).collect::<Vec<_>>());
                }
                match compare(&p, &amount, zero, out) {
                    Ok(_) => {}
                    Err(e) => panic!("neutral LM quote failed: {e}"),
                }
                samples += 1;
            }
        }
    }
    assert_eq!(samples, 200);
}

#[test]
fn random_reward_rounding_order_has_small_rate_large_duration() {
    fixtures();
    let mut r = Rng(0x726f756e64696e67);
    let mut samples = 0usize;
    for zero in [false, true] {
        for out in [false, true] {
            for _ in 0..10 {
                let mut p = generate(&mut r, false);
                let s = ledger_mut(&mut p);
                s.timestamp = u32::MAX as u64 - r.draw(1_000_000);
                s.lm.last_reward_timestamp = 0;
                let rate_max = N::from(1_000_000_000_000_000_000u64);
                let liquidity_max = N::from(1_000_000_000_000_000_000u64);
                s.lm.liquidity = Amount(N::one() + r.log_uniform(&(&liquidity_max - N::one())));
                for tick in &mut s.lm.ticks {
                    tick.liquidity_gross = Amount::zero();
                    tick.liquidity_net = "0".into();
                    tick.reward_growth_outside = Amount::zero();
                }
                s.master_chef.pool_alloc_point = Amount(N::one());
                s.master_chef.total_alloc_point = Amount(N::one());
                let rate = N::one() + r.log_uniform(&(&rate_max - N::one()));
                s.master_chef.latest_period_cake_per_second = Amount(rate.clone());
                s.master_chef.view_reward_per_second = Amount(rate);
                s.master_chef.latest_period_end_time = Amount(N::from(u32::MAX));
                s.master_chef.view_end_time = Amount(N::from(u32::MAX));
                let _ = s;
                if let Err(e) = p.validate() {
                    panic!("reward rounding state invalid: {e}");
                }
                let max = maximum(&p, zero, out);
                let amount = Amount(max.max(N::one()));
                match compare(&p, &amount, zero, out) {
                    Ok(_) => {}
                    Err(e) => panic!("reward rounding quote failed: {e}"),
                }
                samples += 1;
            }
        }
    }
    assert_eq!(samples, 40);
}

#[test]
fn random_protocol_fee_endpoint_halves_are_independent() {
    fixtures();
    let mut r = Rng(0x70726f746f666565);
    let mut samples = 0usize;
    for bsc in [false, true] {
        for zero in [false, true] {
            for rate in [0u32, 10_000u32] {
                for _ in 0..50 {
                    let mut p = generate(&mut r, bsc);
                    let s = ledger_mut(&mut p);
                    if zero {
                        s.fee_protocol = (s.fee_protocol & 0xffff_0000) | rate;
                    } else {
                        s.fee_protocol = (s.fee_protocol & 0xffff) | (rate << 16);
                    }
                    s.core.fee_protocol = s.fee_protocol;
                    if let Err(e) = p.validate() {
                        panic!("protocol fee endpoint invalid: {e}");
                    }
                    let amount = Amount(maximum(&p, zero, false).max(N::one()));
                    match compare(&p, &amount, zero, false) {
                        Ok(_) => {}
                        Err(e) => panic!("protocol fee endpoint quote failed: {e}"),
                    }
                    samples += 1;
                }
            }
        }
    }
    assert_eq!(samples, 400);
}

#[test]
fn random_continuous_ledger_sequences() {
    fixtures();
    let mut r = Rng(0x73657175656e6365);
    let mut groups = 0usize;
    let mut successful = 0usize;
    let mut crossed_successful = 0usize;
    for _ in 0..100 {
        let bsc = r.bit();
        let mut pool = generate(&mut r, bsc);
        let steps = 4 + r.draw(3) as usize;
        let mut group_success = 0usize;
        for _ in 0..steps {
            let zero = r.bit();
            let out = r.bit();
            let max = maximum(&pool, zero, out).max(N::one());
            let amount = Amount(r.log_amount(&max));
            let crossed = trace_count(&pool, &amount, zero, out);
            let q = compare(&pool, &amount, zero, out)
                .unwrap_or_else(|e| panic!("unexpected sequence error {e}"));
            pool = q.next_pool;
            ledger_mut(&mut pool).timestamp += 1 + r.draw(100);
            group_success += 1;
            successful += 1;
            if crossed != 0 {
                crossed_successful += 1;
            }
        }
        assert!(
            group_success >= 3,
            "continuous group had only {group_success} successes"
        );
        groups += 1;
    }
    assert_eq!(groups, 100);
    assert!(successful >= 300);
    assert!(
        crossed_successful >= 100,
        "continuous crossed successes={crossed_successful}"
    );
    println!(
        "continuous groups={groups}, successful trades={successful}, crossed={crossed_successful}"
    );
}

#[test]
fn random_boundary_amounts_are_independent_and_exact() {
    fixtures();
    let mut r = Rng(0x626f756e64617279);
    let mut samples = 0usize;
    let mut max_plus_one_errors = BTreeSet::new();
    for bsc in [false, true] {
        for out in [false, true] {
            for zero in [false, true] {
                for _ in 0..50 {
                    // The curve is intentionally held fixed while all ledger
                    // fields vary, so each boundary amount is tested on a
                    // distinct state without changing its reachable capacity.
                    let p = generate(&mut r, bsc);
                    let max = maximum(&p, zero, out);
                    assert!(max > N::one());
                    match compare(&p, &Amount(N::one()), zero, out) {
                        Ok(_) => {}
                        Err(e) => panic!("one failed {e}"),
                    }
                    match compare(&p, &Amount(&max - N::one()), zero, out) {
                        Ok(_) => {}
                        Err(e) => panic!("max-1 failed {e}"),
                    }
                    match compare(&p, &Amount(max.clone()), zero, out) {
                        Ok(_) => {}
                        Err(e) => panic!("max failed {e}"),
                    }
                    match compare(&p, &Amount(&max + N::one()), zero, out) {
                        Err(e) => {
                            assert!(!e.0.is_empty(), "max+1 rejection lost its code");
                            max_plus_one_errors.insert(e.0);
                        }
                        Ok(_) => panic!("max+1 unexpectedly succeeded"),
                    }
                    samples += 1;
                }
            }
        }
    }
    assert_eq!(samples, 400);
    assert_eq!(
        max_plus_one_errors,
        BTreeSet::from(["V3_TICK_RANGE_INCOMPLETE".into()])
    );
    println!("max+1 error codes={max_plus_one_errors:?}");
    println!("boundary states={samples}");
}

#[test]
fn random_observation_cardinality_crosses_cover_all_write_shapes() {
    fixtures();
    let mut r = Rng(0x6f62736572766174);
    let mut samples = 0usize;
    for bsc in [false, true] {
        for out in [false, true] {
            for shape in 0..4u8 {
                let mut successes = 0usize;
                let mut attempts = 0usize;
                while successes < 50 {
                    attempts += 1;
                    assert!(
                        attempts <= 500,
                        "observation shape {shape} could not produce 50 successes"
                    );
                    let mut p = generate(&mut r, bsc);
                    p.fee_numerator = 100;
                    let s = ledger_mut(&mut p);
                    s.master_chef.pool_fee = 100;
                    match shape {
                        0 => {
                            s.observation_cardinality = 1;
                            s.observation_cardinality_next = 1;
                            s.observation_index = 0;
                            s.observations.truncate(1);
                        }
                        1 => {
                            s.observation_cardinality = 4;
                            s.observation_cardinality_next = 4;
                            s.observation_index = 3;
                            s.observations[3] = s.observations[0].clone();
                        }
                        2 => {
                            s.observation_cardinality = 2;
                            s.observation_cardinality_next = 4;
                            s.observation_index = 0;
                        }
                        _ => {
                            s.observation_cardinality = 2;
                            s.observation_cardinality_next = 4;
                            s.observation_index = 1;
                            s.observations[1] = s.observations[0].clone();
                        }
                    }
                    let _ = s;
                    if let Err(e) = p.validate() {
                        panic!("observation shape {shape} invalid: {e}");
                    }
                    let zero = r.bit();
                    let max = maximum(&p, zero, out);
                    if max > N::zero() {
                        let amount = Amount(max);
                        match compare(&p, &amount, zero, out) {
                            Ok(_) => {}
                            Err(e) => panic!("observation shape {shape} quote failed: {e}"),
                        }
                        successes += 1;
                    }
                }
                samples += successes;
            }
        }
    }
    assert_eq!(samples, 800);
    println!("observation cardinality crossing states={samples}");
}

#[test]
fn random_full_width_ledger_wraparound_crosses() {
    fixtures();
    let mut r = Rng(0x777261707061726f);
    let m256 = N::one() << 256usize;
    let m128 = N::one() << 128usize;
    let m160 = N::one() << 160usize;
    let mut samples = 0usize;
    for bsc in [false, true] {
        for zero in [false, true] {
            for _ in 0..50 {
                let mut p = generate(&mut r, bsc);
                let s = ledger_mut(&mut p);
                s.fee_growth_global0 = Amount(&m256 - N::from(31u8));
                s.fee_growth_global1 = Amount(&m256 - N::from(47u8));
                s.protocol_fees0 = Amount(&m128 - N::from(101u16));
                s.protocol_fees1 = Amount(&m128 - N::from(131u16));
                s.raw_balance0 = Amount(N::one() << 200usize);
                s.raw_balance1 = Amount(N::one() << 200usize);
                s.lm.reward_growth_global = Amount(&m256 - N::from(71u8));
                for (i, t) in s.ticks.iter_mut().enumerate() {
                    let i = i as u64;
                    t.fee_growth_outside0 = Amount(&m256 - N::from(11u64 + r.draw(1_000) + i));
                    t.fee_growth_outside1 = Amount(&m256 - N::from(13u64 + r.draw(1_000) + i));
                    t.tick_cumulative_outside = ((1i64 << 55) - 3 - i as i64).to_string();
                    t.seconds_per_liquidity_outside_x128 =
                        Amount(&m160 - N::from(17u64 + r.draw(1_000) + i));
                    t.seconds_outside = u32::MAX - r.draw(100) as u32;
                }
                for (i, t) in s.lm.ticks.iter_mut().enumerate() {
                    if !t.liquidity_gross.0.is_zero() {
                        t.reward_growth_outside =
                            Amount(&m256 - N::from(19u64 + r.draw(1_000) + i as u64));
                    }
                }
                if let Err(e) = p.validate() {
                    panic!("wrap state invalid: {e}");
                }
                let max = maximum(&p, zero, false).max(N::one());
                let amount = Amount(max.clone());
                match compare(&p, &amount, zero, false) {
                    Ok(_) => {}
                    Err(e) => panic!("wrap quote failed: {e}"),
                }
                samples += 1;
            }
        }
    }
    assert_eq!(samples, 200);
    println!("full-width wraparound states={samples}");
}

#[test]
fn pancake_lm_arbitrary_exact_out_targets_use_log_capacity_and_minimal_inputs() {
    fixtures();
    let mut rng = Rng(0x7a90_1f42);
    let mut successes = [[0usize; 2]; 2];
    let mut rejected = [[0usize; 2]; 2];
    let mut errors = BTreeSet::new();
    let mut maximum_rounding_overpay = [[N::zero(), N::zero()], [N::zero(), N::zero()]];
    for (family, bsc) in [false, true].into_iter().enumerate() {
        for (direction, zero) in [true, false].into_iter().enumerate() {
            let mut state_index = 0usize;
            let mut attempts = 0usize;
            let mut capacity_skipped = 0usize;
            while state_index < 40 {
                attempts += 1;
                assert!(attempts < 500, "unable to generate 50 reachable states");
                let pool = generate(&mut rng, bsc);
                pool.validate()
                    .unwrap_or_else(|e| panic!("generated invalid Pancake LM state: {e}"));
                let maximum = maximum(&pool, zero, true);
                if maximum <= N::from(2u8) {
                    capacity_skipped += 1;
                    continue;
                }
                let bits = maximum.bits() as u64;
                let exponent = rng.draw(bits) as usize;
                let base = (N::one() << exponent).min(maximum.clone());
                let span = (&maximum - &base + N::one()).min(base.clone());
                let logarithmic = &base + rng.bits(span.bits() as usize) % span;
                let targets = [
                    N::one(),
                    N::from(2u8),
                    logarithmic,
                    maximum.clone(),
                    &maximum + N::one(),
                ];
                for target in targets {
                    match compare_fast(&pool, &Amount(target.clone()), zero, true) {
                        Ok(exact_out_quote) => {
                            assert_eq!(exact_out_quote.amount_out.0, target);
                            assert!(exact_out_quote.amount_out.0 >= target);
                            let forward_reference =
                                compare_fast(&pool, &exact_out_quote.consumed_in, zero, false)
                                    .expect("exact-out input must be executable exact-in");
                            assert!(forward_reference.amount_out.0 >= target);
                            if !exact_out_quote.consumed_in.0.is_zero() {
                                let predecessor = &exact_out_quote.consumed_in.0 - N::one();
                                match compare_fast(&pool, &Amount(predecessor), zero, false) {
                                    Ok(previous) => {
                                        if previous.amount_out.0 >= target {
                                            // Pancake LM delegates ExactOut to
                                            // V3's SqrtPriceMath path
                                            // (src/pancake_lm.rs, quote_exact_out_with_trace).
                                            // Its ceil-divided fee and delta steps can make one
                                            // input atom deliver the target. Find the first
                                            // sufficient input in the independent model and
                                            // bound the native-instruction rounding overpay.
                                            let mut lo = N::one();
                                            let mut hi = exact_out_quote.consumed_in.0.clone();
                                            while lo < hi {
                                                let mid = (&lo + &hi) >> 1usize;
                                                let enough = reference(
                                                    &pool,
                                                    &Amount(mid.clone()),
                                                    zero,
                                                    false,
                                                )
                                                .map(|q| q.amount_out.0 >= target)
                                                .unwrap_or(false);
                                                if enough {
                                                    hi = mid;
                                                } else {
                                                    lo = mid + N::one();
                                                }
                                            }
                                            let overpay = &exact_out_quote.consumed_in.0 - &lo;
                                            // The BSC4 adapter performs the same
                                            // ceil-divided V3 step after lazy migration,
                                            // so the two nested instruction layers admit
                                            // at most two atoms of observed overpay.
                                            assert!(
                                                overpay <= N::from(2u8),
                                                "Pancake LM ExactOut rounding overpay {overpay} exceeds two atoms"
                                            );
                                            maximum_rounding_overpay[family][direction] =
                                                maximum_rounding_overpay[family][direction]
                                                    .clone()
                                                    .max(overpay);
                                        } else {
                                            assert!(previous.amount_out.0 < target);
                                        }
                                    }
                                    Err(error) => {
                                        assert!(matches!(
                                            error.0.as_str(),
                                            "ZERO_INPUT" | "V3_NO_ACTIVE_LIQUIDITY"
                                        ));
                                    }
                                }
                            }
                            successes[family][direction] += 1;
                        }
                        Err(error) => {
                            errors.insert(error.0);
                            rejected[family][direction] += 1;
                        }
                    }
                }
                state_index += 1;
            }
            assert!(
                successes[family][direction] >= 150,
                "family={family} zero_for_one={zero} successes={} rejected={} errors={errors:?}",
                successes[family][direction],
                rejected[family][direction]
            );
            eprintln!(
                "pancake-lm family={family} zero_for_one={zero} success={} rejected={} capacity_resampled={} max_rounding_overpay={} errors={errors:?}",
                successes[family][direction],
                rejected[family][direction],
                capacity_skipped,
                maximum_rounding_overpay[family][direction]
            );
            assert!(maximum_rounding_overpay[family][direction] <= N::from(2u8));
        }
    }
}
