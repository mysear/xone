//! The cc683ec9 reference in integration/tools/reference/solana-advanced/orca
//! runs swap_manager and applies the original post-update. Model its fixed-width
//! accumulators as residue classes, and flatten proven arrays before trading.
use super::{amount, ceil, check_swap, fee, gross, price, step, tick_at, Rng};
use num_bigint::{BigInt, BigUint as N};
use num_traits::Zero;
use serde_json::{json, Value};
use xone_domain::{
    err,
    orca::{OrcaRewardInfo as Reward, OrcaWhirlpoolState as State},
    orca_adaptive_state::OrcaAdaptiveState as Oracle,
    orca_token_2022::OrcaToken2022Asset as Asset,
    Amount, Pool, Result,
};
use xone_protocol_math::{orca_two_hop::TwoHopSwap, Swap};

#[path = "orca_two_hop.rs"]
mod two_hop_tests;

const ZERO: &str = "11111111111111111111111111111111";
const REWARDS: &str = "orca-whirlpools-rewards";
fn state(p: &Pool) -> &State {
    p.orca_whirlpool.as_ref().unwrap()
}
fn edit(p: &mut Pool) -> &mut State {
    p.orca_whirlpool.as_mut().unwrap()
}
fn narrow(a: &Amount) -> u128 {
    u128::try_from(&a.0).unwrap()
}
fn ring(n: N) -> Amount {
    amount(n & N::from(u128::MAX))
}
fn flip(g: &Amount, outside: &mut Amount) {
    *outside = ring((&g.0 + (N::from(1u8) << 128usize)) - &outside.0);
}
// Whirlpool has no reward schedule fields. It stores an emission rate, global
// growth and a shared last-update timestamp. Zero rate pauses emission.
fn accrue(s: &mut State) -> Result<()> {
    let elapsed = s
        .bank_unix_timestamp
        .checked_sub(s.reward_last_updated_timestamp)
        .ok_or_else(|| err("ORCA_REWARD_TIMESTAMP"))?;
    if !s.liquidity.0.is_zero() {
        for r in s.reward_infos.iter_mut().filter(|r| r.mint != ZERO) {
            let emitted = &r.emissions_per_second_x64.0 * elapsed;
            if emitted.bits() <= 128 {
                r.growth_global_x64 = ring(&r.growth_global_x64.0 + emitted / &s.liquidity.0);
            }
        }
    }
    s.reward_last_updated_timestamp = s.bank_unix_timestamp;
    Ok(())
}
fn cross(rewards: &[Reward], outside: &mut [Amount]) -> Result<()> {
    if rewards.len() != outside.len() {
        return Err(err("ORCA_REWARD_TICK_WIDTH"));
    }
    for (r, v) in rewards.iter().zip(outside) {
        if r.mint != ZERO {
            flip(&r.growth_global_x64, v)
        }
    }
    Ok(())
}

fn asset(s: &State, a: bool) -> Option<&Asset> {
    let tokens = s.token_2022.as_ref()?;
    if a {
        tokens.token0.as_ref()
    } else {
        tokens.token1.as_ref()
    }
}
fn vault(s: &State, a: bool) -> u64 {
    if a {
        s.raw_vault0
    } else {
        s.raw_vault1
    }
}
fn word(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}
#[derive(Clone, Copy)]
struct Schedule(u16, u64);
impl Schedule {
    // The generated accounts use the two TransferFeeConfig schedules and
    // a single TransferFeeAmount TLV, at offsets 242/260 and 170 respectively.
    fn of(s: &State, a: bool) -> Self {
        let Some(token) = asset(s, a) else {
            return Self(0, 0);
        };
        let m = hex::decode(&token.mint_data).unwrap();
        let offset = if word(&m, 260) <= s.bank_epoch {
            268
        } else {
            250
        };
        Self(
            u16::from_le_bytes(m[offset + 8..offset + 10].try_into().unwrap()),
            word(&m, offset),
        )
    }
    fn net(self, n: u64) -> u64 {
        n - fee(n, self.0, self.1)
    }
    fn debit(self, n: u64) -> Result<u64> {
        gross(n, self.0, self.1).ok_or_else(|| err("TOKEN2022_FEE_OVERFLOW"))
    }
}

// Token-2022 pools use adaptive fees. The generated group width divides the
// tick spacing. Keep every traversal inside the core range, proved per step.
// See reference/orca-adaptive and reference/orca-adaptive-swap.
fn refresh(a: &mut Oracle, now: u64, group: i32) {
    let age = now - a.last_reference_update_timestamp;
    let quiet = age.min(now - a.last_major_swap_timestamp);
    if age > 3600 || quiet >= u64::from(a.filter_period) {
        a.volatility_reference = if age > 3600 || quiet >= u64::from(a.decay_period) {
            0
        } else {
            u32::try_from(N::from(a.reduction_factor) * a.volatility_accumulator / 10000u32)
                .unwrap()
        };
        a.tick_group_index_reference = group;
        a.last_reference_update_timestamp = now;
    }
}
fn rate(a: &mut Oracle, group: i32, base: u32) -> u32 {
    let v = (u64::from(a.volatility_reference)
        + 10000u64 * u64::from(a.tick_group_index_reference.abs_diff(group)))
    .min(u64::from(a.max_volatility_accumulator)) as u32;
    a.volatility_accumulator = v;
    let crossed = N::from(v) * a.tick_group_size;
    let extra = ceil(
        crossed.pow(2) * a.adaptive_fee_control_factor,
        N::from(10_000_000_000_000u64),
    );
    u32::try_from((extra + base).min(N::from(100_000u32))).unwrap()
}

fn accumulator(a: &mut Oracle, group: i32) {
    let v = (u64::from(a.volatility_reference)
        + 10000u64 * u64::from(a.tick_group_index_reference.abs_diff(group)))
    .min(u64::from(a.max_volatility_accumulator)) as u32;
    a.volatility_accumulator = v;
}

#[derive(Default)]
struct Audit {
    protocol: u64,
    lp: u64,
    crossed: Vec<i32>,
    arrays: Vec<i32>,
}

/// Randomize initialized tick positions while keeping each account's bitmap,
/// array sequence, and tick ordering self-consistent. Two nearby directional
/// ticks are retained so amount probes can cross one and two initialized ticks.
pub(super) fn randomize_ticks(s: &mut State, current: i32, left: bool, rng: &mut Rng) {
    let spacing = s.tick_spacing as i32;
    let direction = if left { -1 } else { 1 };
    for array in &mut s.tick_arrays {
        let count = array.ticks.len();
        let start = array.start_tick_index;
        let end = start + 88 * spacing;
        let mut bits = Vec::with_capacity(count);
        for distance in 1..=2 {
            let tick = current + direction * distance * spacing;
            if (start..end).contains(&tick) {
                bits.push(((tick - start) / spacing) as u64);
            }
        }
        while bits.len() < count {
            let bit = rng.range(0, 87);
            if !bits.contains(&bit) {
                bits.push(bit);
            }
        }
        bits.sort_unstable();
        let mut bitmap = N::zero();
        for (tick, bit) in array.ticks.iter_mut().zip(bits) {
            bitmap.set_bit(bit, true);
            tick.tick = start + bit as i32 * spacing;
        }
        array.initialized_bitmap = amount(bitmap);
    }
}

/// Build a Whirlpool account from the contract snapshots, then vary every
/// arithmetic field that is independent of account identity.  Keeping the
/// tick-array addresses and sequence from a verified account makes the
/// generated state pass the same wire validation as a live account while the
/// initialized ticks, liquidity and growth ledgers are genuinely random.
pub(super) fn random_pool(
    rng: &mut Rng,
    adaptive: bool,
    rewards: bool,
    left: bool,
    boundary: u8,
) -> Pool {
    let name = if adaptive {
        if rewards {
            "orca-adaptive-rewards-wire"
        } else {
            "orca-adaptive-wire"
        }
    } else {
        "solana-advanced/orca-rewards"
    };
    let mut p: Pool = if name.starts_with("solana-advanced") {
        serde_json::from_value(fixture(name)["base_pool"].clone()).unwrap()
    } else {
        serde_json::from_value(fixture(name)["snapshot"]["pools"][0].clone()).unwrap()
    };
    if !adaptive {
        if rewards {
            p.protocol = "orca-whirlpools-rewards".into();
            p.adapter_version = "orca-whirlpools/cc683ec9-spl-rewards-1".into();
        } else {
            p.protocol = "orca-whirlpools-static".into();
            p.adapter_version = "orca-whirlpools/cc683ec9-spl-static-1".into();
        }
    }
    let fee_rate = rng.range(0, 60_000);
    p.fee_numerator = fee_rate;
    p.fee_denominator = 1_000_000;
    let s = p.orca_whirlpool.as_mut().unwrap();
    if !adaptive && !rewards {
        s.reward_infos.clear();
        for a in &mut s.tick_arrays {
            for t in &mut a.ticks {
                t.reward_growths_outside.clear();
            }
        }
    }
    let candidates: &[i32] = if left {
        &[-64, 0, 64, 128]
    } else {
        &[-128, -64, 0, 64]
    };
    let current = candidates[rng.range(0, candidates.len() as u64 - 1) as usize];
    s.tick_current_index = current;
    randomize_ticks(s, current, left, rng);
    let lower = super::price(false, current);
    let upper = super::price(false, current + 1);
    s.sqrt_price_x64 = if rng.next() % 3 == 0 {
        amount(lower)
    } else {
        // An interior Q64 price exercises the tick_at path.  The interval is
        // narrow enough to stay in the validated [tick, tick + 1] range.
        let width = upper.saturating_sub(lower);
        amount(lower + width * u128::from(rng.range(0, 1_000)) / 1_000)
    };
    s.bank_slot = 10_000 + rng.range(0, 10_000_000);
    s.bank_epoch = rng.range(0, 10_000);
    s.bank_unix_timestamp = 1_793_000_000 + rng.range(10_000, 1_000_000);
    s.fee_rate = u32::try_from(fee_rate).unwrap();
    s.protocol_fee_rate = u32::try_from(rng.range(0, 2_500)).unwrap();
    s.raw_vault0 = rng.log(1_000_000_000_000_000, 5_000_000_000_000_000);
    s.raw_vault1 = rng.log(1_000_000_000_000_000, 5_000_000_000_000_000);
    // Keep the active liquidity comfortably above every cumulative net delta.
    // This preserves a valid positive liquidity after any initialized tick is
    // crossed in either direction, including the low-end logarithmic bucket.
    let base_liq = rng.log(10_000_000_000, 1_000_000_000_000);
    let mut cumulative = 0i128;
    let reward_active: Vec<bool> = s.reward_infos.iter().map(|r| r.initialized()).collect();
    for a in &mut s.tick_arrays {
        for t in &mut a.ticks {
            let gross = rng.log(100_000_000, 10_000_000_000);
            let magnitude = rng.range(1, gross.min(100_000_000));
            let net = if rng.bit() {
                i128::from(magnitude)
            } else {
                -i128::from(magnitude)
            };
            t.liquidity_gross = amount(gross);
            t.liquidity_net = net.to_string();
            t.fee_growth_outside0 = amount(rng.wide());
            t.fee_growth_outside1 = amount(rng.wide());
            for (i, g) in t.reward_growths_outside.iter_mut().enumerate() {
                if reward_active.get(i).copied().unwrap_or(false) {
                    *g = amount(rng.wide());
                } else {
                    *g = Amount::zero();
                }
            }
            if t.tick <= current {
                cumulative += net;
            }
        }
    }
    let liq = (i128::from(base_liq) + cumulative).max(10_000_000) as u128;
    s.liquidity = amount(liq);
    s.fee_growth_global0 = amount(rng.wide());
    s.fee_growth_global1 = amount(rng.wide());
    s.protocol_fee_owed0 = rng.range(0, 1_000_000);
    s.protocol_fee_owed1 = rng.range(0, 1_000_000);
    s.reward_last_updated_timestamp = s.bank_unix_timestamp.saturating_sub(rng.range(0, 10_000));
    for r in &mut s.reward_infos {
        if r.initialized() {
            r.emissions_per_second_x64 = amount(rng.range(0, 1_000_000));
            r.growth_global_x64 = amount(rng.wide());
        }
    }
    if let Some(a) = &mut s.adaptive {
        let groups = [1u32, 2, 4, 8, 16, 32, 64];
        a.tick_group_size = groups[rng.range(0, groups.len() as u64 - 1) as usize];
        a.filter_period = u32::try_from(rng.range(16, 2_000)).unwrap();
        a.decay_period = a.filter_period + u32::try_from(rng.range(1, 2_000)).unwrap();
        a.reduction_factor = u32::try_from(rng.range(0, 9_999)).unwrap();
        a.adaptive_fee_control_factor = u32::try_from(rng.range(0, 99_999)).unwrap();
        if boundary == 0 {
            // Keep the outside-core boundary focused on the range transition
            // while the adaptive surcharge is disabled for exact integer
            // calibration at this edge.
            a.adaptive_fee_control_factor = 0;
        }
        let max = u32::MAX / a.tick_group_size;
        a.max_volatility_accumulator =
            u32::try_from(rng.range(1, u64::from(max).min(1_000_000))).unwrap();
        a.major_swap_threshold_ticks =
            u32::try_from(rng.range(1, u64::from(s.tick_spacing) * 88)).unwrap();
        a.trade_enable_timestamp = s.bank_unix_timestamp.saturating_sub(1);
        let age = match boundary % 6 {
            0 => u64::from(a.filter_period.saturating_sub(1)),
            1 => u64::from(a.filter_period),
            2 => u64::from(a.filter_period + 1),
            3 => u64::from(a.decay_period.saturating_sub(1)),
            4 => u64::from(a.decay_period),
            _ => u64::from(a.decay_period + 1),
        };
        a.last_reference_update_timestamp = s.bank_unix_timestamp.saturating_sub(age);
        a.last_major_swap_timestamp = s.bank_unix_timestamp.saturating_sub(age);
        a.volatility_reference = if boundary < 3 {
            a.max_volatility_accumulator
        } else {
            u32::try_from(rng.range(0, u64::from(a.max_volatility_accumulator))).unwrap()
        };
        a.volatility_accumulator = if boundary >= 5 {
            a.max_volatility_accumulator
        } else {
            u32::try_from(rng.range(0, u64::from(a.max_volatility_accumulator))).unwrap()
        };
        let group = a.tick_group_size as i32;
        let current_group = current.div_euclid(group);
        a.tick_group_index_reference = if boundary == 0 {
            current_group.saturating_add(2)
        } else {
            current_group
        };
    }
    // The generated token account balances must agree with the raw vaults.
    if let Some(tokens) = &mut s.token_2022 {
        for (asset, balance) in [
            (&mut tokens.token0, s.raw_vault0),
            (&mut tokens.token1, s.raw_vault1),
        ] {
            if let Some(asset) = asset {
                let mut bytes = hex::decode(&asset.vault_data).unwrap();
                bytes[64..72].copy_from_slice(&balance.to_le_bytes());
                asset.vault_data = hex::encode(bytes);
            }
        }
    }
    p.validate().unwrap();
    p
}
fn arithmetic(adaptive: bool) -> xone_domain::Error {
    err(if adaptive {
        "ORCA_ADAPTIVE_SWAP_ARITHMETIC"
    } else {
        "ORCA_ARITHMETIC"
    })
}
fn quote(pool: &Pool, left: bool, exact_in: bool, n: &Amount) -> Result<Swap> {
    model(pool, left, exact_in, n, &mut Audit::default())
}
fn model(pool: &Pool, left: bool, exact_in: bool, n: &Amount, audit: &mut Audit) -> Result<Swap> {
    let size = u64::try_from(&n.0).map_err(|_| err("ORCA_U64_AMOUNT"))?;
    if size == 0 {
        return Err(err(if exact_in {
            "ZERO_INPUT"
        } else {
            "EXACT_OUT_ZERO_OUTPUT"
        }));
    }
    let mut next = pool.clone();
    let s = edit(&mut next);
    let input = Schedule::of(s, left);
    let output = Schedule::of(s, !left);
    let mut budget = if exact_in {
        input.net(size)
    } else {
        output.debit(size)?
    };
    if budget == 0 {
        return Err(err("ORCA_TOKEN2022_ZERO_NET_INPUT"));
    }
    let start = narrow(&s.sqrt_price_x64);
    let limit = if left { -443636 } else { 443636 };
    if start == price(false, limit) {
        return Err(err("ORCA_PRICE_DIRECTION"));
    }
    let stride = s.tick_spacing as i32;
    let span = 88 * stride;
    let first = (s.tick_current_index + if left { 0 } else { stride }).div_euclid(span) * span;
    if !s.tick_arrays.iter().any(|a| a.start_tick_index == first) {
        return Err(err("ORCA_ARRAY_SEARCH_RANGE"));
    }
    let dir = if left { -1 } else { 1 };
    let mut ticks = Vec::new();
    for i in 0..3 {
        let begin = first + i * dir * span;
        if let Some(a) = s.tick_arrays.iter().find(|a| a.start_tick_index == begin) {
            audit.arrays.push(begin);
            ticks.extend(
                a.ticks
                    .iter()
                    .map(|t| t.tick)
                    .filter(|t| (*t <= s.tick_current_index) == left),
            );
        }
    }
    ticks.sort_by_key(|t| dir * t);
    let last = *audit.arrays.last().unwrap();
    let edge = if left {
        last.max(limit)
    } else {
        (last + span - 1).min(limit)
    };
    if ticks.last() != Some(&edge) {
        ticks.push(edge)
    }
    let mut targets = ticks.into_iter();
    let mut index = targets.next().unwrap();
    let mut group = 0;
    if let Some(a) = &mut s.adaptive {
        group = s.tick_current_index.div_euclid(a.tick_group_size as i32);
        refresh(a, s.bank_unix_timestamp, group);
    }
    let bounds = s.adaptive.as_ref().map(|a| {
        // FeeRateManager only inserts group boundaries inside its core range.
        // Outside that range it skips directly to the next initialized tick.
        let distance =
            (a.max_volatility_accumulator - a.volatility_reference).div_ceil(10_000) as i32;
        (
            a.tick_group_index_reference - distance,
            a.tick_group_index_reference + distance,
            a.adaptive_fee_control_factor == 0,
        )
    });
    accrue(s)?;
    let (mut paid, mut received) = (0u64, 0u64);
    let adaptive_arithmetic = s.adaptive.is_some();
    let mut steps = 0;
    while budget > 0 {
        if steps == s.max_steps {
            return Err(err(if s.adaptive.is_some() {
                "ORCA_ADAPTIVE_SWAP_STEP_BUDGET"
            } else {
                "ORCA_STEP_BUDGET"
            }));
        }
        steps += 1;
        let liq = narrow(&s.liquidity);
        let (target_tick, ppm, skip) = if let Some(a) = &mut s.adaptive {
            let at = (group + i32::from(!left)) * a.tick_group_size as i32;
            let (lower, upper, outside) = bounds.unwrap();
            let skip = outside || liq == 0 || if left { group < lower } else { group > upper };
            let next = if skip {
                index
            } else if left {
                index.max(at)
            } else {
                index.min(at)
            };
            let bounded = if skip {
                next
            } else if left {
                next.max(at)
            } else {
                next.min(at)
            };
            (bounded, rate(a, group, s.fee_rate), skip)
        } else {
            (index, s.fee_rate, true)
        };
        let next_tick_price = price(false, index);
        let target = price(false, target_tick);
        let from = narrow(&s.sqrt_price_x64);
        let q = step(false, left, exact_in, true, ppm, liq, from, target, budget)?;
        paid = paid
            .checked_add(q.paid)
            .ok_or_else(|| arithmetic(adaptive_arithmetic))?;
        received = received
            .checked_add(q.out)
            .ok_or_else(|| arithmetic(adaptive_arithmetic))?;
        budget -= if exact_in { q.paid } else { q.out };
        let cut = u64::try_from(N::from(q.fee) * s.protocol_fee_rate / 10000u32).unwrap();
        audit.protocol += cut;
        audit.lp += q.fee - cut;
        if liq > 0 {
            let ledger = if left {
                &mut s.fee_growth_global0
            } else {
                &mut s.fee_growth_global1
            };
            *ledger = ring(&ledger.0 + ((N::from(q.fee - cut) << 64usize) / liq));
        }
        s.sqrt_price_x64 = amount(q.price);
        let crossed_index = index;
        if q.price == next_tick_price {
            if let Some(t) = s
                .tick_arrays
                .iter_mut()
                .flat_map(|a| &mut a.ticks)
                .find(|t| t.tick == index)
            {
                audit.crossed.push(index);
                let delta = t.liquidity_net.parse::<BigInt>().unwrap() * dir;
                s.liquidity = amount(
                    u128::try_from(BigInt::from(liq) + delta)
                        .map_err(|_| arithmetic(s.adaptive.is_some()))?,
                );
                flip(&s.fee_growth_global0, &mut t.fee_growth_outside0);
                flip(&s.fee_growth_global1, &mut t.fee_growth_outside1);
                cross(&s.reward_infos, &mut t.reward_growths_outside)?;
            }
            s.tick_current_index = index - i32::from(left);
            if budget > 0 {
                if index == limit {
                    return Err(err("ORCA_PARTIAL_FILL"));
                }
                index = targets.next().ok_or_else(|| {
                    err(if s.adaptive.is_some() {
                        "ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED"
                    } else {
                        "ORCA_ARRAY_PROOF_EXHAUSTED"
                    })
                })?;
            }
        } else if q.price != from {
            s.tick_current_index = tick_at(false, q.price);
        }
        if let Some(a) = &mut s.adaptive {
            if skip {
                let (last_tick, on_boundary) = if q.price == next_tick_price {
                    (crossed_index, crossed_index % a.tick_group_size as i32 == 0)
                } else {
                    let tick = tick_at(false, q.price);
                    (
                        tick,
                        tick % a.tick_group_size as i32 == 0 && q.price == price(false, tick),
                    )
                };
                let last = if on_boundary && !left {
                    last_tick.div_euclid(a.tick_group_size as i32) - 1
                } else {
                    last_tick.div_euclid(a.tick_group_size as i32)
                };
                if (left && last < group) || (!left && last > group) {
                    accumulator(a, last);
                    group = last;
                }
            }
            group += dir;
        } else {
            group += dir;
        }
    }
    if let Some(a) = &mut s.adaptive {
        let end = narrow(&s.sqrt_price_x64);
        let threshold = (N::from(start.min(end))
            * price(false, a.major_swap_threshold_ticks as i32))
            >> 64usize;
        if N::from(start.max(end)) >= threshold {
            a.last_major_swap_timestamp = s.bank_unix_timestamp
        }
    }
    let user_in = if exact_in { size } else { input.debit(paid)? };
    let user_out = output.net(received);
    if user_out == 0 {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }
    let (credit, debit, owed) = if left {
        (
            &mut s.raw_vault0,
            &mut s.raw_vault1,
            &mut s.protocol_fee_owed0,
        )
    } else {
        (
            &mut s.raw_vault1,
            &mut s.raw_vault0,
            &mut s.protocol_fee_owed1,
        )
    };
    *owed = owed.wrapping_add(audit.protocol);
    *credit = credit.checked_add(paid).ok_or_else(|| {
        if s.adaptive.is_some() {
            err("ORCA_VAULT_OVERFLOW")
        } else {
            arithmetic(false)
        }
    })?;
    *debit = debit.checked_sub(received).ok_or_else(|| {
        if s.adaptive.is_some() {
            err("ORCA_INSUFFICIENT_VAULT")
        } else {
            arithmetic(false)
        }
    })?;
    if let Some(tokens) = &mut s.token_2022 {
        for (t, bal, inc) in [
            (
                &mut tokens.token0,
                s.raw_vault0,
                if left { user_in - paid } else { 0 },
            ),
            (
                &mut tokens.token1,
                s.raw_vault1,
                if left { 0 } else { user_in - paid },
            ),
        ] {
            if let Some(t) = t {
                let mut bytes = hex::decode(&t.vault_data).unwrap();
                let held = word(&bytes, 170)
                    .checked_add(inc)
                    .ok_or_else(|| err("TOKEN2022_WITHHELD_OVERFLOW"))?;
                held.checked_add(bal)
                    .ok_or_else(|| err("TOKEN2022_VAULT_TOTAL_OVERFLOW"))?;
                bytes[170..178].copy_from_slice(&held.to_le_bytes());
                bytes[64..72].copy_from_slice(&bal.to_le_bytes());
                t.vault_data = hex::encode(bytes);
            }
        }
    }
    Ok(Swap {
        consumed_in: amount(user_in),
        amount_out: amount(user_out),
        remaining_in: Amount::zero(),
        next_pool: next,
    })
}

fn route(
    one: &Pool,
    two: &Pool,
    a: bool,
    b: bool,
    exact_in: bool,
    size: &Amount,
) -> Result<TwoHopSwap> {
    let schedule = Schedule::of(state(one), !a);
    // Solve backwards for exact output. Only one vault-to-vault transfer
    // occurs, so pool one must deliver the second curve's *net* credit.
    let (first, second, gross) = if exact_in {
        let first = quote(one, a, true, size)?;
        let gross = vault(state(one), !a) - vault(state(&first.next_pool), !a);
        (first, quote(two, b, true, &amount(gross))?, gross)
    } else {
        let second = quote(two, b, false, size)?;
        let net = vault(state(&second.next_pool), b) - vault(state(two), b);
        let gross = schedule.debit(net)?;
        (quote(one, a, false, &amount(net))?, second, gross)
    };
    Ok(TwoHopSwap {
        first,
        second,
        intermediate_gross: gross,
        intermediate_fee: gross - schedule.net(gross),
    })
}

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../test/contracts/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn calibration() {
    let native = fixture("solana-advanced/orca-rewards");
    let mut counts = [0; 7];
    for c in native["kernels"].as_array().unwrap() {
        let mut s: State = serde_json::from_value(c["pool"]["orca_whirlpool"].clone()).unwrap();
        let mut outside: Vec<Amount> = serde_json::from_value(c["outside"].clone()).unwrap();
        accrue(&mut s).unwrap();
        cross(&s.reward_infos, &mut outside).unwrap();
        assert_eq!(
            json!({"outside":outside,"reward_infos":s.reward_infos}),
            c["expected"]
        );
        counts[0] += 1;
    }
    for (i, rows) in ["cases", "sequences"].into_iter().enumerate() {
        for c in native[rows].as_array().unwrap() {
            let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
            let mut audit = Audit::default();
            let n = c["input"].as_str().unwrap().parse().unwrap();
            match (
                c["expected"]["reverted"].as_bool(),
                model(
                    &p,
                    c["zero_for_one"].as_bool().unwrap(),
                    true,
                    &n,
                    &mut audit,
                ),
            ) {
                (Some(true), Err(e)) => {
                    assert_eq!(e.0, "INSUFFICIENT_OUTPUT");
                    assert_eq!(c["expected"]["reason"], "zero output rejected");
                    counts[3] += 1;
                }
                (None, Ok(q)) => {
                    assert_eq!(q.consumed_in, n);
                    assert_eq!(q.remaining_in, Amount::zero());
                    audit.crossed.sort_unstable();
                    assert_eq!(
                        json!({"amount_out":q.amount_out,"next_pool":q.next_pool,"audit":{
                            "amount_consumed":q.consumed_in,"crossed_ticks":audit.crossed,"lp_fee":audit.lp,
                            "next_protocol_fee":audit.protocol,"selected_array_cap":3,"selected_tick_array_starts":audit.arrays,
                            "original_manager":true,"original_update_after_swap":true,"adaptive_fee_info":null
                        }}),
                        c["expected"],
                        "{}",
                        c["name"]
                    );
                    counts[1 + i] += 1;
                }
                other => panic!("unexpected native case {} {other:?}", c["name"]),
            }
        }
    }
    let exact = fixture("orca-exact-out");
    let bank = fixture("orca-execution-bank");
    let sequences = exact["sequences"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|v| v["steps"].as_array().unwrap());
    for (k, rows) in [
        exact["cases"]
            .as_array()
            .unwrap()
            .iter()
            .chain(sequences)
            .collect::<Vec<_>>(),
        bank["cases"].as_array().unwrap().iter().collect(),
    ]
    .into_iter()
    .enumerate()
    {
        for c in rows
            .into_iter()
            .filter(|c| c["pool"]["protocol"] == REWARDS)
        {
            let p = serde_json::from_value(c["pool"].clone()).unwrap();
            let input = c["exactOut"] == false;
            let n = c[if input { "sellAmount" } else { "target" }]
                .as_str()
                .unwrap()
                .parse()
                .unwrap();
            match (
                c["passed"] == false,
                quote(&p, c["zeroForOne"].as_bool().unwrap(), input, &n),
            ) {
                (true, Err(e)) => {
                    assert_eq!(e.0, "ORCA_ARRAY_PROOF_EXHAUSTED");
                    assert!(c["error"]
                        .as_str()
                        .unwrap()
                        .contains("TickArraySequenceInvalidIndex"));
                    counts[6] += 1;
                }
                (false, Ok(q)) => {
                    assert_eq!(q.consumed_in.to_string(), c["requiredInput"]);
                    assert_eq!(q.amount_out.to_string(), c["actualOutput"]);
                    assert_eq!(q.remaining_in, Amount::zero());
                    assert_eq!(json!(q.next_pool), c["after"], "{}", c["name"]);
                    counts[4 + k] += 1;
                }
                other => panic!("unexpected exact-output/bank row {} {other:?}", c["name"]),
            }
        }
    }
    eprintln!("Orca kernels, swaps, sequence, rejects, exact-out incl. sequence, bank, proof rejects {counts:?}");
    assert_eq!(counts, [5, 12, 4, 2, 32, 28, 8]);
}
fn calibrated() {
    static CHECK: std::sync::Once = std::sync::Once::new();
    CHECK.call_once(calibration);
}

#[test]
fn orca_fixture_and_reward_reference() {
    calibrated();
}
