//! Independent, fixed-seed checks for the two singleton concentrated-liquidity
//! implementations.  The model in this file deliberately does not call the
//! production fee combiner or any quote routine.
use num_bigint::BigUint;
use num_traits::{One, Zero};
use std::collections::BTreeSet;
use xone_domain::singleton::{
    pool_id, ConcentratedState, SingletonAdvancedState, SingletonCLState, DYNAMIC_FEE_FLAG,
    INFINITY_SETTLEMENT_HOOK_MODEL, V4_SETTLEMENT_HOOK_MODEL, ZERO_ADDRESS,
};
use xone_domain::v3::{
    parse_liquidity_net, sqrt_ratio_at_tick, tick_at_sqrt_ratio, V3BitmapWord, V3Tick, MAX_TICK,
    MIN_TICK,
};
use xone_domain::{Amount, Pool, PoolData};
use xone_protocol_math::singleton;

const MILLION: u64 = 1_000_000;
const MANAGER: &str = "0x1111111111111111111111111111111111111111";
const TOKEN0: &str = "0x0000000000000000000000000000000000000001";
const TOKEN1: &str = "0x0000000000000000000000000000000000000002";
const CODE: &str = "1111111111111111111111111111111111111111111111111111111111111111";

#[derive(Clone, Copy)]
struct Rng(u64);
impl Rng {
    fn next(mut self) -> (Self, u64) {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        (self, x ^ (x >> 31))
    }
    fn range(self, n: u64) -> (Self, u64) {
        let (r, x) = self.next();
        (r, x % n)
    }
}

fn ceil(n: BigUint, d: &BigUint) -> BigUint {
    (&n + d - BigUint::one()) / d
}
fn fee_ref(lp: u32, protocol: u32) -> Option<u64> {
    if lp > 1_000_000 || protocol > 1_000_000 {
        return None;
    }
    Some(u64::from(lp) + u64::from(protocol) - u64::from(lp) * u64::from(protocol) / MILLION)
}
fn amount0(a: &BigUint, b: &BigUint, l: &BigUint, up: bool) -> BigUint {
    let lo = a.min(b);
    let hi = a.max(b);
    let n = (l << 96usize) * (hi - lo);
    let d = hi * lo;
    if up {
        ceil(n, &d)
    } else {
        n / d
    }
}
fn diff(a: &BigUint, b: &BigUint) -> BigUint {
    if a >= b {
        a - b
    } else {
        b - a
    }
}
fn amount1(a: &BigUint, b: &BigUint, l: &BigUint, up: bool) -> BigUint {
    let n = l * diff(a, b);
    let d = BigUint::one() << 96usize;
    if up {
        ceil(n, &d)
    } else {
        n / d
    }
}
fn next_price(s: &BigUint, l: &BigUint, amount: &BigUint, zero: bool) -> BigUint {
    if zero {
        let n = l << 96usize;
        let p = amount * s;
        if p.bits() <= 256 && (&n + &p).bits() <= 256 {
            ceil(&n * s, &(&n + p))
        } else {
            ceil(n.clone(), &(&n / s + amount))
        }
    } else {
        s + ((amount << 96usize) / l)
    }
}
fn next_tick(s: &ConcentratedState, tick: i32, zero: bool) -> Result<(i32, bool), String> {
    let c = tick.div_euclid(s.tick_spacing) + i32::from(!zero);
    let pos = c.div_euclid(256);
    let bit = c.rem_euclid(256) as usize;
    let Some(word) = s.tick_words.iter().find(|w| w.word_pos == pos) else {
        return Err("SINGLETON_TICK_RANGE_INCOMPLETE".into());
    };
    let found = if zero {
        (0..=bit).rev().find(|b| word.bitmap.0.bit(*b as u64))
    } else {
        (bit..256).find(|b| word.bitmap.0.bit(*b as u64))
    };
    Ok((
        ((pos * 256 + found.unwrap_or(if zero { 0 } else { 255 }) as i32) * s.tick_spacing)
            .clamp(MIN_TICK, MAX_TICK),
        found.is_some(),
    ))
}

/// Sum credits up to the first unproven bitmap word or an empty-liquidity
/// interval.  This is the independently computed exact-out reachability cap
/// used by the max-1/max/max+1 checks.
fn reachable_output(s: &ConcentratedState, zero: bool) -> BigUint {
    let mut sqrt = s.sqrt_price_x96.0.clone();
    let mut tick = s.tick;
    let mut liq = s.liquidity.0.clone();
    let mut total = BigUint::zero();
    for _ in 0..512 {
        if liq.is_zero() {
            break;
        }
        let Ok((nt, initialized)) = next_tick(s, tick, zero) else {
            break;
        };
        let ts = sqrt_ratio_at_tick(nt).unwrap();
        let available = if zero {
            amount1(&ts, &sqrt, &liq, false)
        } else {
            amount0(&sqrt, &ts, &liq, false)
        };
        total += &available;
        sqrt = ts;
        if initialized {
            let Ok(i) = s.ticks.binary_search_by_key(&nt, |x| x.tick) else {
                break;
            };
            let Ok(net) = parse_liquidity_net(&s.ticks[i].liquidity_net) else {
                break;
            };
            let magnitude = BigUint::from(net.unsigned_abs());
            if (net < 0) ^ zero {
                if liq < magnitude {
                    break;
                }
                liq -= magnitude;
            } else {
                liq += magnitude;
            }
        }
        tick = if zero { nt - 1 } else { nt };
    }
    total
}

fn initialized_crossings_between(before: &SingletonCLState, after: &Pool, zero: bool) -> usize {
    let start = &before.core.sqrt_price_x96.0;
    let end = &after.singleton_cl.as_ref().unwrap().core.sqrt_price_x96.0;
    before
        .core
        .ticks
        .iter()
        .filter(|tick| {
            let boundary = sqrt_ratio_at_tick(tick.tick).unwrap();
            if zero {
                &boundary < start && &boundary >= end
            } else {
                &boundary > start && &boundary <= end
            }
        })
        .count()
}

fn cross(l: &BigUint, net: i128, zero: bool) -> BigUint {
    let m = BigUint::from(net.unsigned_abs());
    if (net < 0) ^ zero {
        l - m
    } else {
        l + m
    }
}

#[derive(Clone, Debug)]
struct RefIn {
    core: ConcentratedState,
    out: BigUint,
    protocol: BigUint,
    fee: u32,
}
fn reference_in(
    s: &SingletonCLState,
    lp: u32,
    input: &BigUint,
    zero: bool,
    advanced: bool,
) -> Result<RefIn, String> {
    if input > &(BigUint::one() << 127usize) {
        return Err("SINGLETON_INPUT_INT256_RANGE".into());
    }
    let protocol = if zero {
        s.protocol_fee0
    } else {
        s.protocol_fee1
    };
    let combined = fee_ref(lp, protocol).ok_or("SINGLETON_LP_FEE_MISMATCH")?;
    if combined > MILLION || (!advanced && combined == MILLION) {
        return Err("SINGLETON_NO_OUTPUT_FEE".into());
    }
    let factor = MILLION - combined;
    let fee = BigUint::from(combined);
    let limit = if zero {
        sqrt_ratio_at_tick(MIN_TICK).unwrap() + 1u32
    } else {
        sqrt_ratio_at_tick(MAX_TICK).unwrap() - 1u32
    };
    let mut rem = input.clone();
    let mut out = BigUint::zero();
    let mut prot = BigUint::zero();
    let mut sqrt = s.core.sqrt_price_x96.0.clone();
    let mut tick = s.core.tick;
    let mut liq = s.core.liquidity.0.clone();
    let mut steps = 0;
    while !rem.is_zero() {
        if steps >= s.core.max_steps {
            return Err("SINGLETON_MAX_STEPS".into());
        }
        steps += 1;
        let start = sqrt.clone();
        let (nt, initialized) = next_tick(&s.core, tick, zero)?;
        let ts = sqrt_ratio_at_tick(nt).unwrap();
        let target = if zero {
            ts.clone().max(limit.clone())
        } else {
            ts.clone().min(limit.clone())
        };
        let available = &rem * factor / MILLION;
        let required = if zero {
            amount0(&target, &sqrt, &liq, true)
        } else {
            amount1(&sqrt, &target, &liq, true)
        };
        let (ns, consumed, f) = if available >= required {
            let f = if factor == 0 {
                BigUint::zero()
            } else {
                ceil(&required * &fee, &BigUint::from(factor))
            };
            (target, required, f)
        } else {
            let ns = next_price(&sqrt, &liq, &available, zero);
            (ns, available.clone(), &rem - &available)
        };
        let received = if zero {
            amount1(&ns, &sqrt, &liq, false)
        } else {
            amount0(&sqrt, &ns, &liq, false)
        };
        let spent = &consumed + &f;
        if protocol > 0 {
            prot += if combined == u64::from(protocol) {
                f.clone()
            } else {
                &spent * protocol / MILLION
            };
        }
        if spent > rem {
            return Err("SINGLETON_INPUT_CONSERVATION".into());
        }
        rem -= spent;
        out += received;
        if out >= (BigUint::one() << 127usize) {
            return Err("SINGLETON_OUTPUT_INT256_RANGE".into());
        }
        sqrt = ns;
        if sqrt == ts {
            if initialized {
                let t = s.core.ticks.binary_search_by_key(&nt, |x| x.tick).unwrap();
                liq = cross(
                    &liq,
                    parse_liquidity_net(&s.core.ticks[t].liquidity_net).unwrap(),
                    zero,
                );
            }
            tick = if zero { nt - 1 } else { nt };
        } else if sqrt != start {
            tick = tick_at_sqrt_ratio(&sqrt).unwrap();
        }
        if sqrt == limit && !rem.is_zero() {
            return Err("SINGLETON_PRICE_LIMIT_REACHED".into());
        }
    }
    if out.is_zero() && !advanced {
        return Err("INSUFFICIENT_OUTPUT".into());
    }
    let mut core = s.core.clone();
    core.sqrt_price_x96 = Amount::checked(sqrt).unwrap();
    core.tick = tick;
    core.liquidity = Amount::checked(liq).unwrap();
    Ok(RefIn {
        core,
        out,
        protocol: prot,
        fee: combined as u32,
    })
}

fn next_price_out(s: &BigUint, l: &BigUint, out: &BigUint, zero: bool) -> BigUint {
    if zero {
        s - ceil(out << 96usize, l)
    } else {
        ceil((l << 96usize) * s, &((l << 96usize) - out * s))
    }
}
fn reference_out(
    s: &SingletonCLState,
    lp: u32,
    target: &BigUint,
    zero: bool,
) -> Result<(ConcentratedState, BigUint), String> {
    let protocol = if zero {
        s.protocol_fee0
    } else {
        s.protocol_fee1
    };
    let combined = fee_ref(lp, protocol).ok_or("SINGLETON_LP_FEE_MISMATCH")?;
    if combined >= MILLION {
        return Err("SINGLETON_NO_OUTPUT_FEE".into());
    }
    let factor = BigUint::from(MILLION - combined);
    let fee = BigUint::from(combined);
    let limit = if zero {
        sqrt_ratio_at_tick(MIN_TICK).unwrap() + 1u32
    } else {
        sqrt_ratio_at_tick(MAX_TICK).unwrap() - 1u32
    };
    let mut rem = target.clone();
    let mut input = BigUint::zero();
    let mut sqrt = s.core.sqrt_price_x96.0.clone();
    let mut tick = s.core.tick;
    let mut liq = s.core.liquidity.0.clone();
    let mut steps = 0;
    while !rem.is_zero() {
        if steps >= s.core.max_steps {
            return Err("SINGLETON_MAX_STEPS".into());
        }
        steps += 1;
        let start = sqrt.clone();
        let (nt, initialized) = next_tick(&s.core, tick, zero)?;
        let ts = sqrt_ratio_at_tick(nt).unwrap();
        let dest = if zero {
            ts.clone().max(limit.clone())
        } else {
            ts.clone().min(limit.clone())
        };
        let available = if zero {
            amount1(&dest, &sqrt, &liq, false)
        } else {
            amount0(&sqrt, &dest, &liq, false)
        };
        let (ns, received) = if rem >= available {
            (dest, available)
        } else {
            (next_price_out(&sqrt, &liq, &rem, zero), rem.clone())
        };
        let consumed = if zero {
            amount0(&ns, &sqrt, &liq, true)
        } else {
            amount1(&sqrt, &ns, &liq, true)
        };
        input += &consumed + ceil(&consumed * &fee, &factor);
        if input > (BigUint::one() << 127usize) {
            return Err("SINGLETON_INPUT_INT256_RANGE".into());
        }
        rem -= received;
        sqrt = ns;
        if sqrt == ts {
            if initialized {
                let i = s.core.ticks.binary_search_by_key(&nt, |x| x.tick).unwrap();
                liq = cross(
                    &liq,
                    parse_liquidity_net(&s.core.ticks[i].liquidity_net).unwrap(),
                    zero,
                );
            }
            tick = if zero { nt - 1 } else { nt };
        } else if sqrt != start {
            tick = tick_at_sqrt_ratio(&sqrt).unwrap();
        }
        if sqrt == limit && !rem.is_zero() {
            return Err("SINGLETON_PRICE_LIMIT_REACHED".into());
        }
    }
    if input.is_zero() {
        return Err("EXACT_OUT_ZERO_OUTPUT".into());
    }
    let mut core = s.core.clone();
    core.sqrt_price_x96 = Amount::checked(sqrt).unwrap();
    core.tick = tick;
    core.liquidity = Amount::checked(liq).unwrap();
    Ok((core, input))
}

fn reference_advanced_in(
    s: &SingletonAdvancedState,
    input: &BigUint,
    zero: bool,
) -> Result<RefIn, String> {
    let hooked = !s.hook_model.is_empty();
    let (lp, core_input) = if hooked {
        if input <= &BigUint::from(7u32) {
            return Err("SINGLETON_HOOK_INPUT_TOO_SMALL".into());
        }
        (17_000, input - 7u32)
    } else {
        (s.snapshot.lp_fee, input.clone())
    };
    let mut out = reference_in(&s.snapshot, lp, &core_input, zero, true)?;
    if hooked {
        if out.out <= BigUint::from(11u32) {
            return Err("SINGLETON_HOOK_OUTPUT_TOO_SMALL".into());
        }
        out.out -= 11u32;
    }
    Ok(out)
}

fn reference_advanced_out(
    s: &SingletonAdvancedState,
    output: &BigUint,
    zero: bool,
) -> Result<(ConcentratedState, BigUint), String> {
    let hooked = !s.hook_model.is_empty();
    let (lp, core_output) = if hooked {
        (17_000, output + 7u32)
    } else {
        (s.snapshot.lp_fee, output.clone())
    };
    let (core, mut input) = reference_out(&s.snapshot, lp, &core_output, zero)?;
    if hooked {
        input += 11u32;
    }
    Ok((core, input))
}

fn log_amount(r: Rng, max_exp: u32) -> (Rng, BigUint) {
    let (r, e) = r.range(u64::from(max_exp) + 1);
    let (r, m) = r.range(1_000_000);
    (
        r,
        BigUint::from(10u32).pow(e as u32) * (BigUint::from(m) + 1u32) / 1_000_000u32 + 1u32,
    )
}
fn random_big(r: Rng, max: &BigUint) -> (Rng, BigUint) {
    let (r, hi) = r.next();
    let (r, lo) = r.next();
    let raw = (BigUint::from(hi) << 64usize) | BigUint::from(lo);
    let value = if max.is_zero() {
        BigUint::one()
    } else {
        raw % max
    };
    (r, value.max(BigUint::one()))
}

fn make_state(mut r: Rng, protocol: &str, i: usize) -> (Rng, Pool, SingletonAdvancedState) {
    // The spacing and anchor are sampled independently.  The anchor is kept
    // away from the protocol edges so the generated contiguous bitmap window
    // can include empty words without becoming an unproven boundary.
    let (r2, spacing_raw) = r.range(4096);
    r = r2;
    let spacing = if i % 16 <= 1 {
        60
    } else {
        spacing_raw as i32 + 1
    };
    let margin = 64;
    let low_anchor = MIN_TICK.div_euclid(spacing) + margin;
    let high_anchor = MAX_TICK.div_euclid(spacing) - margin;
    let span = (high_anchor - low_anchor).max(1) as u64;
    let (r2, anchor_raw) = r.range(span);
    r = r2;
    let mut anchor = low_anchor + anchor_raw as i32;
    // Keep the local gap fixture safely inside one bitmap word while the
    // wider random tick set still spans several words.
    anchor = anchor.div_euclid(256) * 256 + 128;
    if anchor <= low_anchor || anchor >= high_anchor {
        anchor = low_anchor + 256;
    }
    if i % 16 == 0 {
        anchor = low_anchor + 800;
    } else if i % 16 == 1 {
        anchor = high_anchor - 800;
    }
    let (r2, remainder_raw) = r.range(spacing.max(1) as u64);
    r = r2;
    let remainder = remainder_raw as i32;
    let tick = anchor * spacing + remainder;
    if tick <= MIN_TICK + 2 || tick >= MAX_TICK - 2 {
        return make_state(Rng(r.0 ^ 0xa5a5_5a5a), protocol, i.wrapping_add(10));
    }

    // Select 1..12 distinct initialized compressed ticks.  The fixed wide
    // candidates force several bitmap words and at least one empty word while
    // the rest are genuinely random.  The current interval is the interval
    // containing the non-spacing-aligned current tick.
    let mut offsets = vec![-700i32, -350, -1, 1, 350, 700];
    let (r2, extra) = r.range(7);
    r = r2;
    for _ in 0..extra {
        let (r2, raw) = r.range(1401);
        r = r2;
        let candidate = raw as i32 - 700;
        if candidate != 0 && !offsets.contains(&candidate) {
            offsets.push(candidate);
        }
    }
    offsets.sort_unstable();
    offsets.dedup();
    let desired_ticks = 1 + (i % 12);
    offsets.truncate(desired_ticks);
    if offsets.len() == 1 {
        offsets[0] = 1;
    } else {
        if !offsets.iter().any(|off| *off < 0) {
            offsets[0] = -1;
        }
        if !offsets.iter().any(|off| *off > 0) {
            let last = offsets.len() - 1;
            offsets[last] = 1;
        }
        offsets.sort_unstable();
        offsets.dedup();
    }
    let active_index = offsets.partition_point(|off| anchor + *off <= anchor);

    // Construct non-negative interval depths from random 128-bit values.  A
    // common scale keeps every gross below the validator's spacing-dependent
    // max while preserving random low bits and zero/near-zero intervals.
    let num_ticks = (MAX_TICK / spacing - MIN_TICK.div_euclid(spacing) + 1).max(1) as u64;
    let max_gross = ((BigUint::one() << 128usize) - 1u32) / num_ticks;
    let depth_cap = (&max_gross / 4u32)
        .min(BigUint::from(1_000_000_000_000_000_000u64))
        .max(BigUint::from(2u32));
    let mut depths = Vec::with_capacity(offsets.len() + 1);
    for j in 0..=offsets.len() {
        let (r2, mut depth) = random_big(r, &depth_cap);
        r = r2;
        if j == active_index {
            depth = depth.max(BigUint::from(2u32));
        }
        if j > 0 && depth == depths[j - 1] {
            depth += 1u32;
        }
        depths.push(depth);
    }
    let min_usable = (MIN_TICK / spacing) * spacing;
    let max_usable = (MAX_TICK / spacing) * spacing;
    let low_word = (anchor + offsets[0]).div_euclid(256) * 256 * spacing;
    let high_word = ((anchor + offsets[offsets.len() - 1]).div_euclid(256) + 1) * 256 * spacing;
    if low_word <= min_usable {
        depths[0] = BigUint::zero();
    }
    if high_word > max_usable {
        depths[offsets.len()] = BigUint::zero();
    }
    let active_liquidity = depths[active_index].clone();
    if active_liquidity.is_zero() {
        return make_state(Rng(r.0 ^ 0x6d6d_d6d6), protocol, i.wrapping_add(10));
    }

    let mut ticks = Vec::new();
    for (j, off) in offsets.iter().enumerate() {
        let before = &depths[j];
        let after = &depths[j + 1];
        let net = diff(before, after);
        if net.is_zero() {
            continue;
        }
        let tick_value = (anchor + *off) * spacing;
        if !(MIN_TICK..=MAX_TICK).contains(&tick_value) {
            return make_state(Rng(r.0 ^ 0x3c3c_c3c3), protocol, i.wrapping_add(10));
        }
        ticks.push(V3Tick {
            tick: tick_value,
            liquidity_gross: Amount::checked(net.clone()).unwrap(),
            liquidity_net: if after >= before {
                net.to_string()
            } else {
                format!("-{net}")
            },
        });
    }
    ticks.sort_by_key(|t| t.tick);

    let min_pos = ticks
        .first()
        .unwrap()
        .tick
        .div_euclid(spacing)
        .div_euclid(256);
    let max_pos = ticks
        .last()
        .unwrap()
        .tick
        .div_euclid(spacing)
        .div_euclid(256);
    let mut words = Vec::new();
    for pos in min_pos..=max_pos {
        let mut bitmap = BigUint::zero();
        for entry in &ticks {
            let compressed = entry.tick.div_euclid(spacing);
            if compressed.div_euclid(256) == pos {
                bitmap.set_bit(compressed.rem_euclid(256) as u64, true);
            }
        }
        words.push(V3BitmapWord {
            word_pos: pos,
            bitmap: Amount::checked(bitmap).unwrap(),
        });
    }
    // Ensure the generated sample actually exercises an empty whole word.
    if words.len() < 3 {
        return make_state(Rng(r.0 ^ 0x55aa_aa55), protocol, i.wrapping_add(10));
    }

    let (r2, frac) = r.next();
    r = r2;
    let floor = sqrt_ratio_at_tick(tick).unwrap();
    let ceiling = sqrt_ratio_at_tick(tick + 1).unwrap();
    let gap = &ceiling - &floor;
    let price = floor + (&gap * (frac >> 1)) / (BigUint::one() << 63usize);

    let (r2, fee_raw) = r.range(1_000_001);
    r = r2;
    let fee_candidate = fee_raw as u32;
    // SingletonCLState::validate intentionally rejects exactly 1_000_000.
    // Keep that endpoint in the generator stream and clamp only the admitted
    // pool state, while advanced dynamic-fee keys cover the override path.
    let lp = match i % 16 {
        0 => 0,
        1 => 1,
        2 => 3_000,
        3 => 999_000,
        _ => fee_candidate.min(999_999),
    };
    let protocol_cap = if protocol == "uniswap-v4" { 1000 } else { 4000 };
    let (r2, pf0) = r.range(u64::from(protocol_cap) + 1);
    r = r2;
    let (r2, pf1) = r.range(u64::from(protocol_cap) + 1);
    r = r2;
    let (pf0, pf1) = if i % 16 == 0 {
        (0, protocol_cap)
    } else {
        (pf0 as u32, pf1 as u32)
    };
    let params = if protocol == "uniswap-v4" {
        String::new()
    } else {
        format!("0x{:064x}", (spacing as u64) << 16)
    };
    let mut s = SingletonCLState {
        manager: MANAGER.into(),
        manager_code_sha256: CODE.into(),
        pool_id: "0x".to_string() + &"00".repeat(32),
        lp_fee: lp,
        protocol_fee0: pf0,
        protocol_fee1: pf1,
        hooks: ZERO_ADDRESS.into(),
        parameters: params,
        core: ConcentratedState {
            sqrt_price_x96: Amount::checked(price).unwrap(),
            tick,
            liquidity: Amount::checked(active_liquidity).unwrap(),
            tick_spacing: spacing,
            max_steps: 512,
            tick_words: words,
            ticks,
        },
    };
    s.pool_id = pool_id(
        protocol,
        MANAGER,
        TOKEN0,
        TOKEN1,
        lp,
        spacing,
        &s.parameters,
    )
    .unwrap();
    let pool: Pool = PoolData {
        trident_constant_product: None,
        pancake_lm: None,
        pancake_bsc_lm: None,
        slipstream_context: None,
        lfj: None,
        meteora: None,
        pump: None,
        infinity_bin: None,
        singleton_advanced: None,
        multi_asset: None,
        weighted: None,
        raydium_clmm: None,
        orca_whirlpool: None,
        raydium_cpmm: None,
        singleton_cl: Some(s.clone()),
        stable: None,
        v2: None,
        v3: None,
        chain_key: "evm:31337".into(),
        pool_id: format!("{MANAGER}/{}", s.pool_id),
        protocol: protocol.into(),
        token0: TOKEN0.into(),
        token1: TOKEN1.into(),
        reserve0: Amount::zero(),
        reserve1: Amount::zero(),
        fee_numerator: u64::from(lp),
        fee_denominator: MILLION,
        adapter_version: if protocol == "uniswap-v4" {
            "uniswap-v4/core-1"
        } else {
            "pancake-infinity-cl/cl-1"
        }
        .into(),
        token_behavior: "standard".into(),
    }
    .into();
    let mut adv = SingletonAdvancedState {
        protocol: protocol.into(),
        currency0: TOKEN0.into(),
        currency1: TOKEN1.into(),
        key_fee: lp,
        snapshot_block_hash: format!("0x{}", "ab".repeat(32)),
        snapshot: s,
        hook_model: String::new(),
    };
    if i % 10 == 0 {
        adv.key_fee = DYNAMIC_FEE_FLAG;
        if protocol == "uniswap-v4" {
            adv.snapshot.hooks = "0x00000000000000000000000000000000000000cc".into();
            adv.hook_model = V4_SETTLEMENT_HOOK_MODEL.into();
        } else {
            adv.snapshot.parameters = format!("0x{:064x}", (spacing as u64) << 16 | 0xcc0);
            adv.snapshot.hooks = "0x00000000000000000000000000000000000000cc".into();
            adv.hook_model = INFINITY_SETTLEMENT_HOOK_MODEL.into();
        }
    }
    if i % 17 == 0 {
        adv.key_fee = DYNAMIC_FEE_FLAG;
        // 1_000_000 is retained as an input candidate above, but the domain
        // validator rejects that exact LP fee for an admitted snapshot.
        if protocol == "uniswap-v4" {
            adv.snapshot.hooks = "0x00000000000000000000000000000000000000cc".into();
            adv.hook_model = V4_SETTLEMENT_HOOK_MODEL.into();
        } else {
            adv.snapshot.parameters = format!("0x{:064x}", (spacing as u64) << 16 | 0xcc0);
            adv.snapshot.hooks = "0x00000000000000000000000000000000000000cc".into();
            adv.hook_model = INFINITY_SETTLEMENT_HOOK_MODEL.into();
        }
    }
    adv.snapshot.pool_id = adv.key_id().unwrap();
    assert!(
        pool.validate().is_ok(),
        "generated {protocol} state rejected tick={} spacing={} words={:?} liq={} ticks={:?}: {:?}",
        pool.singleton_cl.as_ref().unwrap().core.tick,
        pool.singleton_cl.as_ref().unwrap().core.tick_spacing,
        pool.singleton_cl
            .as_ref()
            .unwrap()
            .core
            .tick_words
            .iter()
            .map(|w| w.word_pos)
            .collect::<Vec<_>>(),
        pool.singleton_cl.as_ref().unwrap().core.liquidity,
        pool.singleton_cl
            .as_ref()
            .unwrap()
            .core
            .ticks
            .iter()
            .map(|t| (&t.tick, &t.liquidity_net))
            .collect::<Vec<_>>(),
        pool.validate()
    );
    assert!(
        adv.validate().is_ok(),
        "generated {protocol} advanced state rejected: {:?}",
        adv.validate()
    );
    (r, pool, adv)
}

fn advanced_pool(s: &SingletonAdvancedState) -> Pool {
    let protocol = format!("{}-advanced", s.protocol);
    PoolData {
        trident_constant_product: None,
        pancake_lm: None,
        pancake_bsc_lm: None,
        slipstream_context: None,
        lfj: None,
        meteora: None,
        pump: None,
        infinity_bin: None,
        singleton_advanced: Some(s.clone()),
        multi_asset: None,
        weighted: None,
        raydium_clmm: None,
        orca_whirlpool: None,
        raydium_cpmm: None,
        singleton_cl: None,
        stable: None,
        v2: None,
        v3: None,
        chain_key: "evm:31337".into(),
        pool_id: format!("{}/{}", s.snapshot.manager, s.snapshot.pool_id),
        protocol,
        token0: s.currency0.clone(),
        token1: s.currency1.clone(),
        reserve0: Amount::zero(),
        reserve1: Amount::zero(),
        fee_numerator: u64::from(s.snapshot.lp_fee),
        fee_denominator: MILLION,
        adapter_version: if s.protocol == "uniswap-v4" {
            "uniswap-v4/core-advanced-1"
        } else {
            "pancake-infinity-cl/cl-advanced-1"
        }
        .into(),
        token_behavior: "standard".into(),
    }
    .into()
}

fn assert_error_code(expected: &str, actual: &xone_domain::Error) {
    assert_eq!(actual.0, expected);
}

fn compare_exact_out(pool: &Pool, target: &BigUint, zero: bool) -> Option<Pool> {
    let s = pool.singleton_cl.as_ref().unwrap();
    let expected = reference_out(s, s.lp_fee, target, zero);
    let got = xone_protocol_math::quote_exact_out(pool, &Amount(target.clone()), zero);
    match (expected, got) {
        (Ok((core, input)), Ok(q)) => {
            assert_eq!(q.amount_in.0, input);
            assert_eq!(q.amount_out, Amount(target.clone()));
            let mut ep = pool.clone();
            ep.singleton_cl.as_mut().unwrap().core = core;
            assert_eq!(q.next_pool, ep);
            Some(q.next_pool)
        }
        (Err(e), Err(g)) => {
            assert_error_code(&e, &g);
            None
        }
        (e, g) => panic!("exact-out reference/production mismatch {e:?} {g:?}"),
    }
}

fn make_gap_pool(mut pool: Pool) -> Pool {
    let s = pool.singleton_cl.as_mut().unwrap();
    let spacing = s.core.tick_spacing;
    let anchor = s.core.tick.div_euclid(spacing) * spacing;
    let offsets = [-3, -2, -1, 1, 2, 3];
    let l = s.core.liquidity.0.clone();
    let mut depths = [
        l.clone(),
        l.clone(),
        BigUint::zero(),
        l.clone(),
        BigUint::zero(),
        l.clone(),
        l,
    ];
    let min_word = (anchor - 3 * spacing).div_euclid(256 * spacing);
    let max_word = (anchor + 3 * spacing).div_euclid(256 * spacing);
    let min_usable = (MIN_TICK / spacing) * spacing;
    let max_usable = (MAX_TICK / spacing) * spacing;
    if min_word * 256 * spacing <= min_usable {
        depths[0] = BigUint::zero();
    }
    if (max_word + 1) * 256 * spacing > max_usable {
        depths[depths.len() - 1] = BigUint::zero();
    }
    s.core.ticks = offsets
        .iter()
        .enumerate()
        .filter_map(|(i, offset)| {
            if depths[i] == depths[i + 1] {
                return None;
            }
            let net = if depths[i + 1] >= depths[i] {
                (&depths[i + 1] - &depths[i]).to_string()
            } else {
                format!("-{}", &depths[i] - &depths[i + 1])
            };
            Some(V3Tick {
                tick: anchor + offset * spacing,
                liquidity_gross: Amount::checked(diff(&depths[i], &depths[i + 1])).unwrap(),
                liquidity_net: net,
            })
        })
        .collect();
    s.core.tick_words = (min_word..=max_word)
        .map(|word_pos| {
            let mut bitmap = BigUint::zero();
            for tick in &s.core.ticks {
                let compressed = tick.tick.div_euclid(spacing);
                if compressed.div_euclid(256) == word_pos {
                    bitmap.set_bit(compressed.rem_euclid(256) as u64, true);
                }
            }
            V3BitmapWord {
                word_pos,
                bitmap: Amount::checked(bitmap).unwrap(),
            }
        })
        .collect();
    let validation = pool.validate();
    assert!(
        validation.is_ok(),
        "gap state must validate: {validation:?}"
    );
    pool
}

#[test]
fn singleton_fixtures_are_checked_field_by_field() {
    let f: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/singleton-quotes.json"
    ))
    .unwrap();
    assert_eq!(f["cases"].as_array().unwrap().len(), 416);
    for c in f["cases"].as_array().unwrap() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let input: Amount = c["input"].as_str().unwrap().parse().unwrap();
        let zero = c["zero_for_one"].as_bool().unwrap();
        let s = p.singleton_cl.as_ref().unwrap();
        let reference = reference_in(s, s.lp_fee, &input.0, zero, false);
        let got = xone_protocol_math::quote_exact_in(&p, &input, zero);
        let e = &c["expected"];
        match (reference, got) {
            (Ok(reference), Ok(q)) => {
                assert!(!e["reverted"].as_bool().unwrap_or(false), "{}", c["name"]);
                assert_eq!(q.amount_out.0, reference.out, "{} amount_out", c["name"]);
                assert_eq!(q.consumed_in, input, "{} consumed_in", c["name"]);
                assert_eq!(q.remaining_in, Amount::zero(), "{} remaining_in", c["name"]);
                assert_eq!(
                    q.amount_out.to_string(),
                    e["amount_out"],
                    "{} amount_out",
                    c["name"]
                );
                assert_eq!(
                    q.consumed_in.to_string(),
                    e["consumed_in"],
                    "{} consumed_in",
                    c["name"]
                );
                assert_eq!(
                    q.remaining_in.to_string(),
                    e["remaining_in"],
                    "{} remaining_in",
                    c["name"]
                );
                let next = &q.next_pool.into_data().singleton_cl.unwrap().core;
                assert_eq!(next, &reference.core, "{} reference next state", c["name"]);
                assert_eq!(next.sqrt_price_x96.to_string(), e["sqrt_price_x96"]);
                assert_eq!(next.tick, e["tick"].as_i64().unwrap() as i32);
                assert_eq!(next.liquidity.to_string(), e["liquidity"]);
            }
            (Err(reference), Err(got)) => {
                assert!(e["reverted"].as_bool().unwrap_or(false), "{}", c["name"]);
                assert_error_code(&reference, &got);
            }
            (reference, got) => panic!(
                "{} reference/production mismatch {reference:?} {got:?}",
                c["name"]
            ),
        }
    }
}

#[test]
fn singleton_advanced_fixtures_are_checked_field_by_field() {
    let f: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/singleton-advanced-quotes.json"
    ))
    .unwrap();
    assert_eq!(f["cases"].as_array().unwrap().len(), 240);
    for c in f["cases"].as_array().unwrap() {
        let s: SingletonAdvancedState = serde_json::from_value(c["snapshot"].clone()).unwrap();
        let input: Amount = c["input"].as_str().unwrap().parse().unwrap();
        let zero = c["zero_for_one"].as_bool().unwrap();
        let reference = reference_advanced_in(&s, &input.0, zero);
        let got = singleton::quote_advanced_exact_in(&s, &input, zero);
        let e = &c["expected"];
        match (reference, got) {
            (Ok(reference), Ok(q)) => {
                assert_eq!(q.amount_out.0, reference.out, "{} amount_out", c["name"]);
                assert_eq!(q.consumed_in, input, "{} consumed_in", c["name"]);
                assert_eq!(q.remaining_in, Amount::zero(), "{} remaining_in", c["name"]);
                assert_eq!(q.swap_fee, reference.fee, "{} swap_fee", c["name"]);
                assert_eq!(
                    q.protocol_amount.0, reference.protocol,
                    "{} protocol_amount",
                    c["name"]
                );
                assert_eq!(q.amount_out.to_string(), e["amount_out"]);
                assert_eq!(q.consumed_in.to_string(), e["consumed_in"]);
                assert_eq!(q.remaining_in.to_string(), e["remaining_in"]);
                assert_eq!(q.swap_fee, e["swap_fee"].as_u64().unwrap() as u32);
                assert_eq!(q.protocol_amount.to_string(), e["protocol_amount"]);
                assert_eq!(q.next_state.snapshot.core, reference.core);
                assert_eq!(
                    q.next_state.snapshot.core.sqrt_price_x96.to_string(),
                    e["sqrt_price_x96"]
                );
                assert_eq!(
                    q.next_state.snapshot.core.tick,
                    e["tick"].as_i64().unwrap() as i32
                );
                assert_eq!(
                    q.next_state.snapshot.core.liquidity.to_string(),
                    e["liquidity"]
                );
            }
            (Err(reference), Err(got)) => assert_error_code(&reference, &got),
            (reference, got) => panic!(
                "{} reference/production mismatch {reference:?} {got:?}",
                c["name"]
            ),
        }
    }
}

#[test]
fn singleton_combined_fee_matches_independent_formula() {
    for lp in [0, 1, 500, 3000, 999_999, 1_000_000] {
        for p in [0, 1, 1000, 4000, 1_000_000] {
            assert_eq!(singleton::combined_swap_fee(lp, p), fee_ref(lp, p));
        }
    }
}

#[test]
fn singleton_true_random_exact_in_and_exact_out_differential() {
    let mut r = Rng(0x51_9a_7f_22_44_11_00_01);
    for protocol in ["uniswap-v4", "pancake-infinity-cl"] {
        for zero in [true, false] {
            let mut ok_in = 0;
            let mut ok_out = 0;
            let mut attempts = 0;
            while ok_in < 200 || ok_out < 200 {
                attempts += 1;
                assert!(attempts < 5000);
                let (rr, pool, adv) = make_state(r, protocol, attempts);
                r = rr;
                let s = pool.singleton_cl.as_ref().unwrap();
                if ok_in < 200 {
                    let (rr, amount) = log_amount(r, 16);
                    r = rr;
                    let amount = Amount(amount);
                    let expected = reference_in(s, s.lp_fee, &amount.0, zero, false);
                    let got = singleton::quote_exact_in(&pool, &amount, zero);
                    match (expected, got) {
                        (Ok(e), Ok(q)) => {
                            assert_eq!(q.amount_out.0, e.out);
                            assert_eq!(q.consumed_in, amount);
                            assert_eq!(q.remaining_in, Amount::zero());
                            let mut ep = pool.clone();
                            ep.singleton_cl.as_mut().unwrap().core = e.core;
                            assert_eq!(q.next_pool, ep);
                            ok_in += 1;
                        }
                        (Err(e), Err(g)) => assert_error_code(&e, &g),
                        (a, b) => panic!("in mismatch {a:?} {b:?}"),
                    }
                }
                if ok_out < 200 {
                    let (rr, target) = log_amount(r, 16);
                    r = rr;
                    let expected = reference_out(s, s.lp_fee, &target, zero);
                    let got = singleton::quote_exact_out(&pool, &Amount(target.clone()), zero);
                    match (expected, got) {
                        (Ok((core, input)), Ok(q)) => {
                            assert_eq!(q.amount_out, Amount(target.clone()));
                            assert_eq!(q.amount_in.0, input);
                            let mut ep = pool.clone();
                            ep.singleton_cl.as_mut().unwrap().core = core;
                            assert_eq!(q.next_pool, ep);
                            ok_out += 1;
                        }
                        (Err(e), Err(g)) => assert_error_code(&e, &g),
                        (a, b) => panic!("out mismatch {a:?} {b:?}"),
                    }
                }
                let _ = adv;
            }
            assert!(ok_in >= 200 && ok_out >= 200);
        }
    }
}

#[test]
fn singleton_advanced_random_exact_in_differential() {
    let mut r = Rng(0x71_9a_7f_22_44_11_00_09);
    for protocol in ["uniswap-v4", "pancake-infinity-cl"] {
        for zero in [true, false] {
            let mut n = 0;
            let mut tries = 0;
            while n < 200 {
                tries += 1;
                assert!(tries < 5000);
                let (rr, _, s) = make_state(r, protocol, tries);
                r = rr;
                let (rr, a) = log_amount(r, 16);
                r = rr;
                let exp = reference_advanced_in(&s, &a, zero);
                let got = singleton::quote_advanced_exact_in(&s, &Amount(a.clone()), zero);
                match (exp, got) {
                    (Ok(exp), Ok(got)) => {
                        assert_eq!(got.amount_out.0, exp.out);
                        assert_eq!(got.consumed_in, Amount(a.clone()));
                        assert_eq!(got.remaining_in, Amount::zero());
                        assert_eq!(got.swap_fee, exp.fee);
                        assert_eq!(got.protocol_amount.0, exp.protocol);
                        let mut expected_state = s.clone();
                        expected_state.snapshot.core = exp.core;
                        assert_eq!(got.next_state, expected_state);
                        n += 1;
                    }
                    (Err(exp), Err(got)) => assert_error_code(&exp, &got),
                    (exp, got) => panic!("advanced mismatch {exp:?} {got:?}"),
                }
            }
        }
    }
}

#[test]
fn singleton_advanced_random_exact_out_differential() {
    let mut r = Rng(0x71_9a_7f_22_44_11_00_19);
    for protocol in ["uniswap-v4", "pancake-infinity-cl"] {
        for zero in [true, false] {
            let mut n = 0;
            let mut tries = 0;
            while n < 200 {
                tries += 1;
                assert!(tries < 5000);
                let (rr, _, s) = make_state(r, protocol, tries + 1000);
                r = rr;
                let (rr, target) = log_amount(r, 16);
                r = rr;
                let expected = reference_advanced_out(&s, &target, zero);
                let pool = advanced_pool(&s);
                let got = xone_protocol_math::quote_exact_out(&pool, &Amount(target.clone()), zero);
                match (expected, got) {
                    (Ok((core, input)), Ok(q)) => {
                        assert_eq!(q.amount_out, Amount(target.clone()));
                        assert_eq!(q.amount_in.0, input);
                        let mut ep = pool.clone();
                        ep.singleton_advanced.as_mut().unwrap().snapshot.core = core;
                        assert_eq!(q.next_pool, ep);
                        n += 1;
                    }
                    (Err(exp), Err(got)) => assert_error_code(&exp, &got),
                    (exp, got) => panic!("advanced exact-out mismatch {exp:?} {got:?}"),
                }
            }
        }
    }
}

#[test]
fn singleton_exact_out_boundary_and_crossing_samples_are_counted() {
    let mut r = Rng(0x33_44_55_66_77_88_99_aa);
    let mut one = 0;
    let mut two = 0;
    let mut crossed = 0;
    let mut crossed_two = 0;
    let mut edge = 0;
    let mut max_minus_one = 0;
    let mut max_exact = 0;
    let mut max_plus_rejected = 0;
    let mut max_minus_states = BTreeSet::new();
    let mut max_exact_states = BTreeSet::new();
    let mut max_plus_states = BTreeSet::new();
    let mut max_plus_errors: BTreeSet<String> = BTreeSet::new();
    let mut distinct = BTreeSet::new();
    for i in 0..400 {
        let (rr, p, _) = make_state(
            r,
            if i % 2 == 0 {
                "uniswap-v4"
            } else {
                "pancake-infinity-cl"
            },
            i + 3000,
        );
        r = rr;
        let zero = i % 2 == 0;
        let s = p.singleton_cl.as_ref().unwrap();
        let mut reachable = reachable_output(&s.core, zero);
        let mut adjusted = 0;
        while reachable > BigUint::one()
            && !matches!(
                reference_out(s, s.lp_fee, &reachable, zero),
                Ok((_, ref input)) if !input.is_zero()
            )
            && adjusted < 10_000
        {
            reachable -= 1u32;
            adjusted += 1;
        }
        if !matches!(
            reference_out(s, s.lp_fee, &reachable, zero),
            Ok((_, ref input)) if !input.is_zero()
        ) {
            continue;
        }
        if reachable > BigUint::one() {
            let key = (
                s.core.tick,
                s.core.tick_spacing,
                s.lp_fee,
                s.protocol_fee0,
                s.protocol_fee1,
                zero,
            );
            for (which, target) in [
                (0u8, &reachable - 1u32),
                (1u8, reachable.clone()),
                (2u8, &reachable + 1u32),
            ] {
                let post = compare_exact_out(&p, &target, zero);
                let success = post.is_some();
                match which {
                    0 => {
                        assert!(success, "max-1 must be reachable");
                        max_minus_one += 1;
                        max_minus_states.insert(key);
                        if initialized_crossings_between(s, &post.unwrap(), zero) >= 2 {
                            crossed_two += 1;
                        }
                    }
                    1 => {
                        assert!(success, "max must be reachable");
                        max_exact += 1;
                        max_exact_states.insert(key);
                        if initialized_crossings_between(s, &post.unwrap(), zero) >= 2 {
                            crossed_two += 1;
                        }
                    }
                    _ => {
                        assert!(!success, "max+1 must reject");
                        max_plus_rejected += 1;
                        if let Err(error) = reference_out(s, s.lp_fee, &target, zero) {
                            max_plus_errors.insert(error);
                        }
                        max_plus_states.insert(key);
                    }
                }
            }
        }
        for target in [
            BigUint::one(),
            BigUint::from(2u32),
            BigUint::from(1_000_000u32),
        ] {
            let got = xone_protocol_math::quote_exact_out(&p, &Amount(target.clone()), zero);
            if let Ok(q) = got {
                distinct.insert((
                    s.core.tick,
                    s.core.tick_spacing,
                    s.lp_fee,
                    s.protocol_fee0,
                    s.protocol_fee1,
                ));
                if target == BigUint::one() {
                    one += 1;
                }
                if target == BigUint::from(2u32) {
                    two += 1;
                }
                if q.next_pool.singleton_cl.as_ref().unwrap().core.tick != s.core.tick {
                    crossed += 1;
                }
                if q.next_pool
                    .singleton_cl
                    .as_ref()
                    .unwrap()
                    .core
                    .sqrt_price_x96
                    == s.core.sqrt_price_x96
                {
                    edge += 1;
                }
            }
        }
        // A target equal to the first step's exact credit exercises the
        // inclusive tick-boundary transition, independently of random size.
        let (nt, _) = next_tick(&s.core, s.core.tick, zero).unwrap();
        let boundary_sqrt = sqrt_ratio_at_tick(nt).unwrap();
        let boundary_target = if zero {
            amount1(
                &boundary_sqrt,
                &s.core.sqrt_price_x96.0,
                &s.core.liquidity.0,
                false,
            )
        } else {
            amount0(
                &s.core.sqrt_price_x96.0,
                &boundary_sqrt,
                &s.core.liquidity.0,
                false,
            )
        };
        if !boundary_target.is_zero() {
            for (which, target) in [
                (0u8, &boundary_target - 1u32),
                (1u8, boundary_target.clone()),
                (2u8, &boundary_target + 1u32),
            ] {
                let post = compare_exact_out(&p, &target, zero);
                if let Some(post) = post {
                    if which == 1
                        && post.singleton_cl.as_ref().unwrap().core.sqrt_price_x96
                            == Amount::checked(boundary_sqrt.clone()).unwrap()
                    {
                        edge += 1;
                    }
                }
            }
        }
    }
    assert!(
        one >= 50
            && two >= 50
            && crossed_two >= 50
            && edge >= 20
            && max_minus_one >= 50
            && max_exact >= 50
            && max_minus_states.len() >= 50
            && max_exact_states.len() >= 50
            && max_plus_states.len() >= 50
            && max_plus_rejected >= 50,
        "boundary counts one={one} two={two} crossed={crossed} crossed-two={crossed_two} edge={edge} max-1={max_minus_one} max={max_exact} max+1 rejected={max_plus_rejected} max+1 errors={max_plus_errors:?} distinct={}",
        distinct.len()
    );
    assert!(distinct.len() >= 50);
}

#[test]
fn singleton_random_rejections_preserve_error_codes() {
    let mut r = Rng(0xdead_beef_4321_9876);
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    for protocol in ["uniswap-v4", "pancake-infinity-cl"] {
        for i in 0..50 {
            let (rr, mut p, _) = make_state(r, protocol, i);
            r = rr;
            let input = Amount::zero();
            let e = xone_protocol_math::quote_exact_in(&p, &input, i % 2 == 0).unwrap_err();
            assert_error_code("ZERO_INPUT", &e);
            *counts.entry(e.0).or_default() += 1;
            let e =
                xone_protocol_math::quote_exact_in(&p, &Amount(BigUint::one() << 128usize), true)
                    .unwrap_err();
            assert_error_code("SINGLETON_INPUT_INT256_RANGE", &e);
            *counts.entry(e.0).or_default() += 1;
            p.token_behavior = "tax".into();
            let e2 =
                xone_protocol_math::quote_exact_in(&p, &Amount(BigUint::one()), true).unwrap_err();
            assert_error_code("TOKEN_BEHAVIOR_UNSUPPORTED", &e2);
            *counts.entry(e2.0).or_default() += 1;
            let (rr, mut limited, _) = make_state(r, protocol, i + 100);
            r = rr;
            let original = limited.singleton_cl.as_ref().unwrap();
            if fee_ref(original.lp_fee, original.protocol_fee0).unwrap_or(MILLION + 1) >= MILLION
                || fee_ref(original.lp_fee, original.protocol_fee1).unwrap_or(MILLION + 1)
                    >= MILLION
            {
                continue;
            }
            limited.singleton_cl.as_mut().unwrap().core.max_steps = 1;
            let ls = limited.singleton_cl.as_ref().unwrap();
            let mut zero_dir = true;
            let mut first_tick = next_tick(&ls.core, ls.core.tick, zero_dir).unwrap().0;
            let mut first_sqrt = sqrt_ratio_at_tick(first_tick).unwrap();
            let mut received = amount1(
                &first_sqrt,
                &ls.core.sqrt_price_x96.0,
                &ls.core.liquidity.0,
                false,
            );
            if received.bits() >= 127 {
                zero_dir = false;
                first_tick = next_tick(&ls.core, ls.core.tick, zero_dir).unwrap().0;
                first_sqrt = sqrt_ratio_at_tick(first_tick).unwrap();
                received = amount0(
                    &ls.core.sqrt_price_x96.0,
                    &first_sqrt,
                    &ls.core.liquidity.0,
                    false,
                );
            }
            if received.bits() >= 127 {
                continue;
            }
            let required = if zero_dir {
                amount0(
                    &first_sqrt,
                    &ls.core.sqrt_price_x96.0,
                    &ls.core.liquidity.0,
                    true,
                )
            } else {
                amount1(
                    &ls.core.sqrt_price_x96.0,
                    &first_sqrt,
                    &ls.core.liquidity.0,
                    true,
                )
            };
            if required.bits() >= 126 {
                continue;
            }
            let combined = fee_ref(
                ls.lp_fee,
                if zero_dir {
                    ls.protocol_fee0
                } else {
                    ls.protocol_fee1
                },
            )
            .unwrap() as u32;
            let first_fee = ceil(
                &required * combined,
                &BigUint::from(MILLION - u64::from(combined)),
            );
            let mut max_step_input = required + first_fee + 1u32;
            let e = loop {
                match xone_protocol_math::quote_exact_in(
                    &limited,
                    &Amount(max_step_input.clone()),
                    zero_dir,
                ) {
                    Err(e) => break e,
                    Ok(_) => {
                        max_step_input <<= 1usize;
                        assert!(max_step_input.bits() < 127);
                    }
                }
            };
            assert_error_code("SINGLETON_MAX_STEPS", &e);
            *counts.entry(e.0).or_default() += 1;
            let e =
                xone_protocol_math::quote_exact_out(&limited, &Amount::zero(), true).unwrap_err();
            assert_error_code("EXACT_OUT_ZERO_OUTPUT", &e);
            *counts.entry(e.0).or_default() += 1;
        }
    }
    for code in [
        "ZERO_INPUT",
        "SINGLETON_INPUT_INT256_RANGE",
        "TOKEN_BEHAVIOR_UNSUPPORTED",
        "SINGLETON_MAX_STEPS",
        "EXACT_OUT_ZERO_OUTPUT",
    ] {
        assert!(
            counts.get(code).copied().unwrap_or_default() >= 10,
            "{code}: {counts:?}"
        );
    }
}

#[test]
fn singleton_liquidity_gaps_and_price_extremes_are_validated_and_counted() {
    let mut r = Rng(0x44aa_9911_22bb_8833);
    let mut successes = [[0usize; 2]; 2];
    let mut mode_successes = [[[0usize; 2]; 2]; 2];
    let mut extremes = BTreeSet::new();
    for protocol_index in 0..2 {
        let protocol = if protocol_index == 0 {
            "uniswap-v4"
        } else {
            "pancake-infinity-cl"
        };
        for zero_index in 0..2 {
            let zero = zero_index == 0;
            for mode in 0..2 {
                let mut count = 0;
                let mut attempts = 0;
                while count < 25 {
                    attempts += 1;
                    assert!(attempts < 2000, "unable to find gap success");
                    let (rr, base, _) = make_state(r, protocol, attempts + 7000);
                    r = rr;
                    let base_core = &base.singleton_cl.as_ref().unwrap().core;
                    if base_core.tick.unsigned_abs() > 700_000 {
                        extremes.insert((protocol, base_core.tick, base_core.tick_spacing));
                    }
                    if base_core.tick < MIN_TICK + 100_000 || base_core.tick > MAX_TICK - 100_000 {
                        continue;
                    }
                    let pool = make_gap_pool(base);
                    let s = pool.singleton_cl.as_ref().unwrap();
                    let first_tick = next_tick(&s.core, s.core.tick, zero).unwrap().0;
                    let first_sqrt = sqrt_ratio_at_tick(first_tick).unwrap();
                    let first_credit = if zero {
                        amount1(
                            &first_sqrt,
                            &s.core.sqrt_price_x96.0,
                            &s.core.liquidity.0,
                            false,
                        )
                    } else {
                        amount0(
                            &s.core.sqrt_price_x96.0,
                            &first_sqrt,
                            &s.core.liquidity.0,
                            false,
                        )
                    };
                    let target = if mode == 0 {
                        let required = if zero {
                            amount0(
                                &first_sqrt,
                                &s.core.sqrt_price_x96.0,
                                &s.core.liquidity.0,
                                true,
                            )
                        } else {
                            amount1(
                                &s.core.sqrt_price_x96.0,
                                &first_sqrt,
                                &s.core.liquidity.0,
                                true,
                            )
                        };
                        let combined = fee_ref(
                            s.lp_fee,
                            if zero {
                                s.protocol_fee0
                            } else {
                                s.protocol_fee1
                            },
                        )
                        .unwrap_or(MILLION - 1);
                        Amount::checked(
                            ceil(&required * MILLION, &BigUint::from(MILLION - combined)) + 100u32,
                        )
                        .unwrap()
                    } else {
                        Amount::checked(first_credit + 100u32).unwrap()
                    };
                    if mode == 0 {
                        let expected = reference_in(s, s.lp_fee, &target.0, zero, false);
                        let got = singleton::quote_exact_in(&pool, &target, zero);
                        match (expected, got) {
                            (Ok(e), Ok(q)) => {
                                assert_eq!(q.amount_out.0, e.out);
                                let mut ep = pool.clone();
                                ep.singleton_cl.as_mut().unwrap().core = e.core;
                                assert_eq!(q.next_pool, ep);
                                count += 1;
                            }
                            (Err(e), Err(g)) => assert_error_code(&e, &g),
                            (e, g) => panic!("gap exact-in mismatch {e:?} {g:?}"),
                        }
                    } else {
                        let expected = reference_out(s, s.lp_fee, &target.0, zero);
                        let got = singleton::quote_exact_out(&pool, &target, zero);
                        match (expected, got) {
                            (Ok((core, input)), Ok(q)) => {
                                assert_eq!(q.amount_in.0, input);
                                let mut ep = pool.clone();
                                ep.singleton_cl.as_mut().unwrap().core = core;
                                assert_eq!(q.next_pool, ep);
                                count += 1;
                            }
                            (Err(e), Err(g)) => assert_error_code(&e, &g),
                            (e, g) => panic!("gap exact-out mismatch {e:?} {g:?}"),
                        }
                    }
                }
                successes[protocol_index][zero_index] += count;
                mode_successes[protocol_index][zero_index][mode] = count;
            }
        }
    }
    println!("liquidity-gap protocol/direction/mode counts={mode_successes:?}");
    assert!(mode_successes.iter().flatten().flatten().all(|n| *n >= 25));
    assert!(successes.iter().flatten().all(|n| *n >= 50));
    assert!(extremes.len() >= 20, "extreme states: {}", extremes.len());

    let (_, base, _) = make_state(Rng(0x55aa), "uniswap-v4", 9000);
    let mut empty = make_gap_pool(base);
    empty.singleton_cl.as_mut().unwrap().core.liquidity = Amount::zero();
    let got =
        singleton::quote_exact_in(&empty, &Amount(BigUint::from(1_000u32)), true).unwrap_err();
    assert_error_code("SINGLETON_WINDOW_LIQUIDITY", &got);
    let got = singleton::quote_exact_out(&empty, &Amount(BigUint::one()), false).unwrap_err();
    assert_error_code("SINGLETON_WINDOW_LIQUIDITY", &got);
}

#[test]
fn singleton_continuous_random_sequences_match_post_state() {
    let mut r = Rng(0x1234_5678_9abc_def0);
    let mut groups = 0;
    let mut successes = 0;
    let mut direction_counts = [[0usize; 2]; 2];
    while groups < 100 {
        let protocol = if groups % 2 == 0 {
            "uniswap-v4"
        } else {
            "pancake-infinity-cl"
        };
        let (rr, mut pool, _) = make_state(r, protocol, groups);
        r = rr;
        let mut group_successes = 0;
        let mut attempts = 0;
        while group_successes < 4 {
            attempts += 1;
            assert!(
                attempts < 40,
                "continuous group could not produce four successes"
            );
            let (rr, dir) = r.range(2);
            r = rr;
            let (rr, mode) = r.range(2);
            r = rr;
            let (rr, amount) = log_amount(r, 6);
            r = rr;
            let zero = dir == 0;
            let state = pool.singleton_cl.as_ref().unwrap().clone();
            if mode == 0 {
                let expected = reference_in(&state, state.lp_fee, &amount, zero, false);
                let got = singleton::quote_exact_in(&pool, &Amount(amount.clone()), zero);
                match (expected, got) {
                    (Ok(e), Ok(q)) => {
                        assert_eq!(q.amount_out.0, e.out);
                        assert_eq!(q.consumed_in, Amount(amount.clone()));
                        let mut ep = pool.clone();
                        ep.singleton_cl.as_mut().unwrap().core = e.core;
                        assert_eq!(q.next_pool, ep);
                        pool = q.next_pool;
                        group_successes += 1;
                        successes += 1;
                        direction_counts[dir as usize][0] += 1;
                    }
                    (Err(e), Err(g)) => assert_error_code(&e, &g),
                    (e, g) => panic!("continuous exact-in mismatch {e:?} {g:?}"),
                }
            } else {
                let expected = reference_out(&state, state.lp_fee, &amount, zero);
                let got = singleton::quote_exact_out(&pool, &Amount(amount.clone()), zero);
                match (expected, got) {
                    (Ok((core, input)), Ok(q)) => {
                        assert_eq!(q.amount_out, Amount(amount.clone()));
                        assert_eq!(q.amount_in.0, input);
                        let mut ep = pool.clone();
                        ep.singleton_cl.as_mut().unwrap().core = core;
                        assert_eq!(q.next_pool, ep);
                        pool = q.next_pool;
                        group_successes += 1;
                        successes += 1;
                        direction_counts[dir as usize][1] += 1;
                    }
                    (Err(e), Err(g)) => assert_error_code(&e, &g),
                    (e, g) => panic!("continuous exact-out mismatch {e:?} {g:?}"),
                }
            }
        }
        groups += 1;
    }
    println!(
        "continuous groups={groups} successes={successes} direction/mode={direction_counts:?}"
    );
    assert!(groups >= 100 && successes >= 350);
    assert!(direction_counts.iter().flatten().all(|n| *n > 0));
}

#[test]
fn singleton_advanced_hook_continuous_random_sequences_match_post_state() {
    let mut r = Rng(0xaabb_ccdd_1122_3344);
    let mut counts = [[[0usize; 2]; 2]; 2];
    for protocol_index in 0..2 {
        let protocol = if protocol_index == 0 {
            "uniswap-v4"
        } else {
            "pancake-infinity-cl"
        };
        for zero_index in 0..2 {
            for mode in 0..2 {
                let mut successes = 0;
                let mut attempts = 0;
                while successes < 50 {
                    attempts += 1;
                    assert!(attempts < 500, "hook sample generation stalled");
                    let (rr, _, state) = make_state(r, protocol, attempts * 10);
                    r = rr;
                    if state.hook_model.is_empty() {
                        continue;
                    }
                    let (rr, amount) = log_amount(r, 8);
                    r = rr;
                    let zero = zero_index == 0;
                    if mode == 0 {
                        let expected = reference_advanced_in(&state, &amount, zero);
                        let got = singleton::quote_advanced_exact_in(
                            &state,
                            &Amount(amount.clone()),
                            zero,
                        );
                        match (expected, got) {
                            (Ok(e), Ok(q)) => {
                                assert_eq!(q.amount_out.0, e.out);
                                assert_eq!(q.consumed_in, Amount(amount.clone()));
                                let mut es = state.clone();
                                es.snapshot.core = e.core;
                                assert_eq!(q.next_state, es);
                                successes += 1;
                            }
                            (Err(e), Err(g)) => assert_error_code(&e, &g),
                            (e, g) => panic!("hook exact-in mismatch {e:?} {g:?}"),
                        }
                    } else {
                        let expected = reference_advanced_out(&state, &amount, zero);
                        let pool = advanced_pool(&state);
                        let got = xone_protocol_math::quote_exact_out(
                            &pool,
                            &Amount(amount.clone()),
                            zero,
                        );
                        match (expected, got) {
                            (Ok((core, input)), Ok(q)) => {
                                assert_eq!(q.amount_out, Amount(amount.clone()));
                                assert_eq!(q.amount_in.0, input);
                                let mut ep = pool.clone();
                                ep.singleton_advanced.as_mut().unwrap().snapshot.core = core;
                                assert_eq!(q.next_pool, ep);
                                successes += 1;
                            }
                            (Err(e), Err(g)) => assert_error_code(&e, &g),
                            (e, g) => panic!("hook exact-out mismatch {e:?} {g:?}"),
                        }
                    }
                }
                counts[protocol_index][zero_index][mode] = successes;
            }
        }
    }
    println!("advanced hook direction/mode counts={counts:?}");
    assert!(counts.iter().flatten().flatten().all(|n| *n >= 50));
}

#[test]
fn singleton_price_overflow_fallback_matches_reference() {
    let fixtures: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/singleton-quotes.json"
    ))
    .unwrap();
    let mut samples = Vec::new();
    for case in fixtures["cases"].as_array().unwrap() {
        if !case["name"]
            .as_str()
            .unwrap()
            .contains("/sqrt-edge/800000/true/")
        {
            continue;
        }
        let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let protocol = pool.protocol.clone();
        let token0 = pool.token0.clone();
        let token1 = pool.token1.clone();
        {
            let s = pool.singleton_cl.as_mut().unwrap();
            s.lp_fee = 0;
            s.protocol_fee0 = 0;
            s.protocol_fee1 = 0;
            s.pool_id = pool_id(
                &protocol,
                &s.manager,
                &token0,
                &token1,
                s.lp_fee,
                s.core.tick_spacing,
                &s.parameters,
            )
            .unwrap();
        }
        pool.fee_numerator = 0;
        pool.pool_id = format!(
            "{}/{}",
            pool.singleton_cl.as_ref().unwrap().manager,
            pool.singleton_cl.as_ref().unwrap().pool_id
        );
        if pool.validate().is_err() {
            continue;
        }
        let s = pool.singleton_cl.as_ref().unwrap();
        let (first_tick, _) = next_tick(&s.core, s.core.tick, true).unwrap();
        let first_sqrt = sqrt_ratio_at_tick(first_tick).unwrap();
        let required = amount0(
            &first_sqrt,
            &s.core.sqrt_price_x96.0,
            &s.core.liquidity.0,
            true,
        );
        let mut input = BigUint::one();
        while (&input * &s.core.sqrt_price_x96.0).bits() <= 256 {
            input <<= 1usize;
        }
        for multiplier in 1u32..=4 {
            let candidate = &input * multiplier;
            if candidate <= (BigUint::one() << 127usize) && candidate < required {
                samples.push((pool.clone(), candidate));
            }
        }
    }
    let mut exercised = 0;
    let mut overflow_branch = 0;
    for (pool, input) in samples {
        let s = pool.singleton_cl.as_ref().unwrap();
        let product = &input * &s.core.sqrt_price_x96.0;
        let numerator = &s.core.liquidity.0 << 96usize;
        if product.bits() > 256 || (&numerator + &product).bits() > 256 {
            overflow_branch += 1;
        }
        exercised += 1;
        let expected = reference_in(s, s.lp_fee, &input, true, false);
        let got = singleton::quote_exact_in(&pool, &Amount(input.clone()), true);
        match (expected, got) {
            (Ok(e), Ok(q)) => {
                assert_eq!(q.amount_out.0, e.out);
                let mut ep = pool.clone();
                ep.singleton_cl.as_mut().unwrap().core = e.core;
                assert_eq!(q.next_pool, ep);
            }
            (Err(e), Err(g)) => assert_error_code(&e, &g),
            (e, g) => panic!("overflow fallback mismatch {e:?} {g:?}"),
        }
    }
    assert!(exercised >= 10, "overflow fallback samples={exercised}");
    assert!(
        overflow_branch >= 10,
        "overflow branch samples={overflow_branch}"
    );
}
