//! Independent randomized differential model for the classic SPL adaptive Whirlpool swap.
//!
//! The arithmetic below is deliberately local to this test. It follows the pinned Orca
//! `swap_manager`/`swap_math` source in `test/contracts/orca-adaptive*.json` and the
//! corresponding production-source formulas in `src/orca.rs::amount_delta`,
//! `src/orca.rs::compute_swap_mode`, `src/orca_adaptive.rs::update_reference`,
//! `src/orca_adaptive.rs::update_volatility_accumulator`, and
//! `src/orca_adaptive.rs::update_major_swap_timestamp`. Token-A deltas round up for an
//! input and down for an output, token-B deltas use the Q64 product shift with the
//! matching direction, exact-output computes the required input with a ceiling, and
//! protocol fee is `floor(fee * rate / 10_000)`. No production swap, fee, or volatility
//! helper is called by the reference implementation.
use num_bigint::BigUint;
use num_traits::Zero;
use std::collections::BTreeSet;
use xone_domain::orca_math::{
    sqrt_price_from_tick, tick_from_sqrt_price, MAX_SQRT_PRICE_X64, MAX_TICK, MIN_SQRT_PRICE_X64,
    MIN_TICK,
};
use xone_protocol_math::orca_adaptive::AdaptiveFeeInfo;
use xone_protocol_math::orca_adaptive_swap::{
    self as prod, AdaptiveExactInParams, AdaptiveSwapOracle, AdaptiveSwapResult,
    AdaptiveSwapReward, AdaptiveSwapState, AdaptiveSwapTick, AdaptiveSwapTickArray,
};

const FEE_DEN: u64 = 1_000_000;
const PROTO_DEN: u64 = 10_000;
const VOL_SCALE: u64 = 10_000;
const MAX_AGE: u64 = 3600;
const TOKEN: &str = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";

#[derive(Clone, Debug, PartialEq, Eq)]
struct RefStep {
    array_index: usize,
    group: i32,
    fee_rate: u32,
    skip: bool,
    target: u128,
    next_price: u128,
    liquidity_before: u128,
    liquidity_after: u128,
    amount_in: u64,
    amount_out: u64,
    fee_amount: u64,
    crossed_initialized_tick: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct RefResult {
    amount_in: u64,
    amount_out: u64,
    amount_remaining: u64,
    lp_fee: u64,
    protocol_fee: u64,
    next_state: AdaptiveSwapState,
    steps: Vec<RefStep>,
}

fn ceil_div(n: u128, d: u128) -> u128 {
    n / d + u128::from(n % d != 0)
}
fn price(t: i32) -> u128 {
    u128::try_from(sqrt_price_from_tick(t).unwrap()).unwrap()
}
fn delta(p: u128, target: u128, l: u128, token_a: bool, up: bool) -> Option<u64> {
    let diff = p.abs_diff(target);
    if token_a {
        let n = (BigUint::from(l) * BigUint::from(diff)) << 64usize;
        let d = BigUint::from(p) * BigUint::from(target);
        let mut q = &n / &d;
        if up && &n % &d != BigUint::zero() {
            q += 1u8;
        }
        u64::try_from(q).ok()
    } else {
        let p = l.checked_mul(diff)?;
        let mut q = p >> 64;
        if up && p & u128::from(u64::MAX) != 0 {
            q = q.checked_add(1)?;
        }
        u64::try_from(q).ok()
    }
}
fn step(
    remaining: u64,
    fee: u32,
    l: u128,
    p: u128,
    target: u128,
    exact_in: bool,
    left: bool,
) -> Option<(u64, u64, u128, u64)> {
    let initial = delta(p, target, l, left == exact_in, exact_in);
    let avail = if exact_in {
        (u128::from(remaining) * u128::from(FEE_DEN - u64::from(fee)) / u128::from(FEE_DEN)) as u64
    } else {
        remaining
    };
    let next = if initial.is_some_and(|x| x <= avail) {
        target
    } else if left == exact_in {
        if avail == 0 {
            p
        } else {
            let n = (BigUint::from(l) * BigUint::from(p)) << 64usize;
            let shifted = BigUint::from(l) << 64usize;
            let prod = BigUint::from(p) * BigUint::from(avail);
            let den = if exact_in {
                shifted + prod
            } else {
                if shifted <= prod {
                    return None;
                } else {
                    shifted - prod
                }
            };
            let q = (&n / &den) + u8::from(&n % &den != BigUint::zero());
            u128::try_from(q).ok()?
        }
    } else {
        let x = u128::from(avail) << 64;
        let mut d = x.checked_div(l)?;
        if !exact_in && x % l != 0 {
            d = d.checked_add(1)?;
        }
        if exact_in {
            p.checked_add(d)?
        } else {
            p.checked_sub(d)?
        }
    };
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&next) {
        return None;
    }
    let unfixed = delta(p, next, l, left != exact_in, !exact_in)?;
    let at = next == target;
    let fixed = if !at || initial.is_none() {
        delta(p, next, l, left == exact_in, exact_in)?
    } else {
        initial?
    };
    let (ain, aout) = if exact_in {
        (fixed, unfixed)
    } else {
        (unfixed, fixed.min(remaining))
    };
    let feeamt = if exact_in && !at {
        remaining.checked_sub(ain)?
    } else {
        u64::try_from(
            (BigUint::from(ain) * BigUint::from(fee) / BigUint::from(FEE_DEN - u64::from(fee)))
                + u8::from(
                    (BigUint::from(ain) * BigUint::from(fee))
                        % BigUint::from(FEE_DEN - u64::from(fee))
                        != BigUint::zero(),
                ),
        )
        .ok()?
    };
    Some((ain, aout, next, feeamt))
}

#[derive(Clone)]
struct RefManager {
    left: bool,
    static_fee: u16,
    group: i32,
    info: AdaptiveFeeInfo,
}
impl RefManager {
    fn begin(s: &AdaptiveSwapState, p: AdaptiveExactInParams) -> Result<Self, String> {
        let c = s.oracle.adaptive_fee_info.constants;
        let mut info = s.oracle.adaptive_fee_info;
        if c.filter_period == 0
            || c.decay_period <= c.filter_period
            || c.adaptive_fee_control_factor >= 100_000
            || c.max_volatility_accumulator as u64 * c.tick_group_size as u64 > u32::MAX as u64
            || c.reduction_factor >= 10_000
            || c.tick_group_size == 0
            || c.tick_group_size > s.tick_spacing
            || s.tick_spacing % c.tick_group_size != 0
            || c.major_swap_threshold_ticks == 0
            || c.major_swap_threshold_ticks as i32 > s.tick_spacing as i32 * 88
        {
            return Err("ORCA_ADAPTIVE_INVALID_CONSTANTS".into());
        }
        if !((MIN_TICK - 1)..=MAX_TICK).contains(&s.tick_current_index) || s.fee_rate > 60_000 {
            return Err("ORCA_ADAPTIVE_INVALID_CONTEXT".into());
        }
        if s.oracle.adaptive_fee_info.variables.volatility_reference > c.max_volatility_accumulator
            || s.oracle.adaptive_fee_info.variables.volatility_accumulator
                > c.max_volatility_accumulator
            || !((MIN_TICK - 1).div_euclid(c.tick_group_size as i32)
                ..=MAX_TICK.div_euclid(c.tick_group_size as i32))
                .contains(
                    &s.oracle
                        .adaptive_fee_info
                        .variables
                        .tick_group_index_reference,
                )
        {
            return Err("ORCA_ADAPTIVE_INVALID_STATE".into());
        }
        if p.timestamp < s.oracle.trade_enable_timestamp {
            return Err("ORCA_ADAPTIVE_TRADE_NOT_ENABLED".into());
        }
        let latest = info
            .variables
            .last_reference_update_timestamp
            .max(info.variables.last_major_swap_timestamp);
        if p.timestamp < latest {
            return Err("ORCA_ADAPTIVE_INVALID_TIMESTAMP".into());
        }
        let elapsed = p.timestamp - latest;
        let age = p.timestamp - info.variables.last_reference_update_timestamp;
        let group = s.tick_current_index.div_euclid(c.tick_group_size as i32);
        if age > MAX_AGE {
            info.variables.tick_group_index_reference = group;
            info.variables.volatility_reference = 0;
            info.variables.last_reference_update_timestamp = p.timestamp;
        } else if elapsed >= c.filter_period as u64 {
            info.variables.tick_group_index_reference = group;
            info.variables.volatility_reference = if elapsed < c.decay_period as u64 {
                (info.variables.volatility_accumulator as u64 * c.reduction_factor as u64 / 10_000)
                    as u32
            } else {
                0
            };
            info.variables.last_reference_update_timestamp = p.timestamp;
        }
        Ok(Self {
            left: p.a_to_b,
            static_fee: s.fee_rate,
            group,
            info,
        })
    }
    fn update(&mut self) {
        let d = self
            .info
            .variables
            .tick_group_index_reference
            .abs_diff(self.group) as u64;
        self.info.variables.volatility_accumulator =
            ((self.info.variables.volatility_reference as u64 + d * VOL_SCALE)
                .min(self.info.constants.max_volatility_accumulator as u64)) as u32;
    }
    fn fee(&self) -> u32 {
        let c = self.info.constants;
        let x = self.info.variables.volatility_accumulator as u128 * c.tick_group_size as u128;
        let n = c.adaptive_fee_control_factor as u128 * x * x;
        let d = 100_000u128 * VOL_SCALE as u128 * VOL_SCALE as u128;
        (self.static_fee as u128 + ceil_div(n, d).min(100_000)).min(100_000) as u32
    }
    fn advance(&mut self) {
        self.group += if self.left { -1 } else { 1 };
    }
    fn skip(&mut self, current: u128, tick_price: u128, tick: i32) {
        let size = self.info.constants.tick_group_size as i32;
        let t = if current == tick_price {
            tick
        } else {
            tick_from_sqrt_price(&BigUint::from(current)).unwrap()
        };
        let boundary = if current == tick_price {
            tick % size == 0
        } else {
            t % size == 0 && current == price(t)
        };
        let last = if boundary && !self.left {
            t / size - 1
        } else {
            t.div_euclid(size)
        };
        if (self.left && last < self.group) || (!self.left && last > self.group) {
            self.info.variables.volatility_accumulator = ((self.info.variables.volatility_reference
                as u64
                + self
                    .info
                    .variables
                    .tick_group_index_reference
                    .abs_diff(last) as u64
                    * VOL_SCALE)
                .min(self.info.constants.max_volatility_accumulator as u64))
                as u32;
            self.group = last;
        }
        self.advance();
    }
    fn target(&self, target: u128) -> (u128, bool) {
        let c = self.info.constants;
        if c.adaptive_fee_control_factor == 0 {
            return (target, true);
        };
        let dist = (c.max_volatility_accumulator - self.info.variables.volatility_reference)
            .div_ceil(VOL_SCALE as u32) as i32;
        let lo = self.info.variables.tick_group_index_reference - dist;
        let hi = self.info.variables.tick_group_index_reference + dist;
        if self.group < lo {
            return (
                if self.left {
                    target
                } else {
                    target.min(price(lo * c.tick_group_size as i32))
                },
                true,
            );
        }
        if self.group > hi {
            return (
                if self.left {
                    target.max(price(
                        hi * c.tick_group_size as i32 + c.tick_group_size as i32,
                    ))
                } else {
                    target
                },
                true,
            );
        }
        let b = price(
            (self.group * c.tick_group_size as i32
                + if self.left {
                    0
                } else {
                    c.tick_group_size as i32
                })
            .clamp(MIN_TICK, MAX_TICK),
        );
        (
            if self.left {
                target.max(b)
            } else {
                target.min(b)
            },
            false,
        )
    }
}
fn next_tick(
    s: &AdaptiveSwapState,
    order: &[usize],
    mut seq: usize,
    mut tick: i32,
    left: bool,
) -> Result<(usize, i32), String> {
    let spacing = s.tick_spacing as i32;
    let span = 88 * spacing;
    loop {
        let a = s
            .tick_arrays
            .get(*order.get(seq).ok_or("ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED")?)
            .ok_or("ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED")?;
        let shift = if left { 0 } else { spacing };
        if tick < a.start_tick_index - shift || tick >= a.start_tick_index + span - shift {
            return Err("ORCA_ADAPTIVE_SWAP_ARRAY_SEARCH".into());
        }
        let c = if left {
            a.ticks.iter().rev().find(|x| x.tick <= tick)
        } else {
            a.ticks.iter().find(|x| x.tick > tick)
        };
        if let Some(t) = c {
            return Ok((seq, t.tick));
        }
        if left && a.start_tick_index <= MIN_TICK {
            return Ok((seq, MIN_TICK));
        }
        if !left && a.start_tick_index + span > MAX_TICK {
            return Ok((seq, MAX_TICK));
        }
        if seq + 1 == order.len() {
            return Ok((
                seq,
                if left {
                    a.start_tick_index
                } else {
                    a.start_tick_index + span - 1
                },
            ));
        }
        tick = if left {
            a.start_tick_index - 1
        } else {
            a.start_tick_index + span - 1
        };
        seq += 1;
    }
}

fn reference(
    s: &AdaptiveSwapState,
    p: AdaptiveExactInParams,
    exact_in: bool,
) -> Result<RefResult, String> {
    if s.token_program != TOKEN {
        return Err("ORCA_ADAPTIVE_SWAP_TOKEN_PROGRAM_UNSUPPORTED".into());
    }
    if s.whirlpool == [0; 32] || s.oracle.whirlpool != s.whirlpool || s.oracle.reserved.len() != 128
    {
        return Err("ORCA_ADAPTIVE_SWAP_ORACLE_BINDING".into());
    }
    if s.reward_infos.iter().any(|r| {
        r.mint != [0; 32]
            || r.vault != [0; 32]
            || r.emissions_per_second_x64 != 0
            || r.growth_global_x64 != 0
    }) {
        return Err("ORCA_ADAPTIVE_SWAP_REWARDS_UNSUPPORTED".into());
    }
    if p.timestamp < s.reward_last_updated_timestamp {
        return Err("ORCA_ADAPTIVE_SWAP_REWARD_TIMESTAMP".into());
    }
    if s.tick_spacing == 0
        || s.fee_rate > 60_000
        || s.protocol_fee_rate > 2500
        || !(1..=8192).contains(&p.max_steps)
    {
        return Err("ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT".into());
    }
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&s.sqrt_price_x64) {
        return Err("ORCA_ADAPTIVE_SWAP_PRICE".into());
    }
    let pt = tick_from_sqrt_price(&BigUint::from(s.sqrt_price_x64))
        .map_err(|_| "ORCA_ADAPTIVE_SWAP_TICK_PRICE".to_string())?;
    if s.tick_current_index != pt
        && !(s.tick_current_index == pt - 1 && s.sqrt_price_x64 == price(pt))
    {
        return Err("ORCA_ADAPTIVE_SWAP_TICK_PRICE".into());
    }
    if !(1..=7).contains(&s.tick_arrays.len()) {
        return Err("ORCA_ADAPTIVE_SWAP_ARRAY_PROOF".into());
    }
    let spacing = i32::from(s.tick_spacing);
    let span = 88 * spacing;
    for (i, a) in s.tick_arrays.iter().enumerate() {
        let valid_start = a.start_tick_index == MIN_TICK.div_euclid(span) * span
            || (a.start_tick_index >= MIN_TICK
                && a.start_tick_index <= MAX_TICK
                && a.start_tick_index % span == 0);
        if a.layout != "fixed" {
            return Err("ORCA_ADAPTIVE_SWAP_ARRAY_LAYOUT_UNSUPPORTED".into());
        }
        if a.whirlpool != s.whirlpool
            || !valid_start
            || a.initialized_bitmap >> 88 != 0
            || (i > 0 && a.start_tick_index != s.tick_arrays[i - 1].start_tick_index + span)
        {
            return Err("ORCA_ADAPTIVE_SWAP_ARRAY_PROOF".into());
        }
        let mut bitmap = 0u128;
        let mut previous = None;
        for t in &a.ticks {
            if !(MIN_TICK..=MAX_TICK).contains(&t.tick)
                || t.tick < a.start_tick_index
                || t.tick >= a.start_tick_index + span
                || t.tick % spacing != 0
                || previous.is_some_and(|v| t.tick <= v)
                || t.liquidity_gross == 0
                || t.liquidity_net.unsigned_abs() > t.liquidity_gross
                || t.reward_growths_outside != [0; 3]
            {
                return Err("ORCA_ADAPTIVE_SWAP_TICK_PROOF".into());
            }
            bitmap |= 1u128 << ((t.tick - a.start_tick_index) / spacing);
            previous = Some(t.tick);
        }
        if bitmap != a.initialized_bitmap {
            return Err("ORCA_ADAPTIVE_SWAP_BITMAP".into());
        }
    }
    if p.amount == 0 {
        return Err("ORCA_ADAPTIVE_SWAP_ZERO_AMOUNT".into());
    }
    let lim = if p.sqrt_price_limit == 0 {
        if p.a_to_b {
            MIN_SQRT_PRICE_X64
        } else {
            MAX_SQRT_PRICE_X64
        }
    } else {
        p.sqrt_price_limit
    };
    if !(MIN_SQRT_PRICE_X64..=MAX_SQRT_PRICE_X64).contains(&lim)
        || (p.a_to_b && lim >= s.sqrt_price_x64)
        || (!p.a_to_b && lim <= s.sqrt_price_x64)
    {
        return Err("ORCA_ADAPTIVE_SWAP_PRICE_LIMIT".into());
    }
    let mut m = RefManager::begin(s, p)?;
    let span = 88 * s.tick_spacing as i32;
    let shift = if p.a_to_b { 0 } else { s.tick_spacing as i32 };
    let first = s
        .tick_arrays
        .iter()
        .position(|a| {
            s.tick_current_index >= a.start_tick_index - shift
                && s.tick_current_index < a.start_tick_index + span - shift
        })
        .ok_or("ORCA_ADAPTIVE_SWAP_ARRAY_SEARCH")?;
    let order: Vec<usize> = if p.a_to_b {
        (0..=first).rev().collect()
    } else {
        (first..s.tick_arrays.len()).collect()
    };
    let mut n = s.clone();
    let mut rem = p.amount;
    let mut out: u64 = 0;
    let mut consumed: u64 = 0;
    let mut fees: u64 = 0;
    let mut proto: u64 = 0;
    let mut global = if p.a_to_b {
        s.fee_growth_global_a
    } else {
        s.fee_growth_global_b
    };
    let other = if p.a_to_b {
        s.fee_growth_global_b
    } else {
        s.fee_growth_global_a
    };
    let mut cur = s.sqrt_price_x64;
    let mut tick = s.tick_current_index;
    let mut l = s.liquidity;
    let mut seq = 0;
    let mut steps = Vec::new();
    while rem > 0 && cur != lim {
        let (ai, ft) = next_tick(&n, &order, seq, tick, p.a_to_b)?;
        let tp = price(ft);
        let target = if p.a_to_b { lim.max(tp) } else { lim.min(tp) };
        loop {
            if steps.len() >= p.max_steps as usize {
                return Err("ORCA_ADAPTIVE_SWAP_STEP_BUDGET".into());
            }
            m.update();
            let group_before = m.group;
            let fr = m.fee();
            let (bounded, skip) = if l == 0 {
                (target, true)
            } else {
                m.target(target)
            };
            let (ain, aout, np, fee) =
                step(rem, fr, l, cur, bounded, exact_in, p.a_to_b).ok_or("ORCA_ARITHMETIC")?;
            let paid = ain
                .checked_add(fee)
                .ok_or("ORCA_ADAPTIVE_SWAP_ARITHMETIC")?;
            consumed = consumed
                .checked_add(paid)
                .ok_or("ORCA_ADAPTIVE_SWAP_ARITHMETIC")?;
            rem = rem
                .checked_sub(if exact_in { paid } else { aout })
                .ok_or("ORCA_ADAPTIVE_SWAP_ARITHMETIC")?;
            out = out
                .checked_add(aout)
                .ok_or("ORCA_ADAPTIVE_SWAP_ARITHMETIC")?;
            fees += fee;
            let pd = (u128::from(fee) * u128::from(s.protocol_fee_rate) / PROTO_DEN as u128) as u64;
            proto = proto.wrapping_add(pd);
            if l > 0 {
                global = global.wrapping_add((u128::from(fee - pd) << 64) / l)
            }
            let mut crossed = false;
            let lb = l;
            if np == tp {
                let a = &mut n.tick_arrays[order[ai]];
                if let Some(tk) = a.ticks.iter_mut().find(|t| t.tick == ft) {
                    let d = if p.a_to_b {
                        tk.liquidity_net.wrapping_neg()
                    } else {
                        tk.liquidity_net
                    };
                    l = if d >= 0 {
                        l.checked_add(d as u128)
                    } else {
                        l.checked_sub(d.unsigned_abs())
                    }
                    .ok_or("ORCA_ADAPTIVE_SWAP_ARITHMETIC")?;
                    let (ga, gb) = if p.a_to_b {
                        (global, other)
                    } else {
                        (other, global)
                    };
                    tk.fee_growth_outside_a = ga.wrapping_sub(tk.fee_growth_outside_a);
                    tk.fee_growth_outside_b = gb.wrapping_sub(tk.fee_growth_outside_b);
                    crossed = true;
                }
                let off = (ft - a.start_tick_index).div_euclid(s.tick_spacing as i32);
                seq = if (p.a_to_b && off == 0) || (!p.a_to_b && off == 87) {
                    ai + 1
                } else {
                    ai
                };
                tick = if p.a_to_b { ft - 1 } else { ft };
            } else if np != cur {
                tick = tick_from_sqrt_price(&BigUint::from(np))
                    .map_err(|_| "ORCA_ADAPTIVE_SWAP_ARITHMETIC".to_string())?;
            }
            cur = np;
            if skip {
                m.skip(cur, tp, ft)
            } else {
                m.advance()
            }
            steps.push(RefStep {
                array_index: ai,
                group: group_before,
                fee_rate: fr,
                skip,
                target: bounded,
                next_price: cur,
                liquidity_before: lb,
                liquidity_after: l,
                amount_in: ain,
                amount_out: aout,
                fee_amount: fee,
                crossed_initialized_tick: crossed,
            });
            if rem == 0 || cur == target {
                break;
            }
        }
    }
    if !exact_in && rem > 0 && p.sqrt_price_limit == 0 {
        return Err("ORCA_ADAPTIVE_PARTIAL_FILL_UNSUPPORTED".into());
    }
    let factor = price(
        s.oracle
            .adaptive_fee_info
            .constants
            .major_swap_threshold_ticks as i32,
    );
    let prod = (BigUint::from(s.sqrt_price_x64.min(cur)) * BigUint::from(factor)) >> 64usize;
    if s.sqrt_price_x64.max(cur) >= u128::try_from(prod).unwrap() {
        m.info.variables.last_major_swap_timestamp = p.timestamp
    }
    n.oracle.adaptive_fee_info = m.info;
    n.sqrt_price_x64 = cur;
    n.tick_current_index = tick;
    n.liquidity = l;
    n.reward_last_updated_timestamp = p.timestamp;
    if p.a_to_b {
        n.fee_growth_global_a = global;
        n.protocol_fee_owed_a = n.protocol_fee_owed_a.wrapping_add(proto)
    } else {
        n.fee_growth_global_b = global;
        n.protocol_fee_owed_b = n.protocol_fee_owed_b.wrapping_add(proto)
    }
    Ok(RefResult {
        amount_in: consumed,
        amount_out: out,
        amount_remaining: rem,
        lp_fee: fees - proto,
        protocol_fee: proto,
        next_state: n,
        steps,
    })
}

fn same(a: &AdaptiveSwapResult, b: &RefResult) {
    assert_eq!(a.amount_in, b.amount_in);
    assert_eq!(a.amount_out, b.amount_out);
    assert_eq!(a.amount_remaining, b.amount_remaining);
    assert_eq!(a.lp_fee, b.lp_fee);
    assert_eq!(a.protocol_fee, b.protocol_fee);
    assert_eq!(
        serde_json::to_value(&a.next_state).unwrap(),
        serde_json::to_value(&b.next_state).unwrap()
    );
    assert_eq!(a.steps.len(), b.steps.len());
    for (x, y) in a.steps.iter().zip(&b.steps) {
        assert_eq!(
            (
                x.group,
                x.fee_rate,
                x.skip,
                x.target,
                x.next_price,
                x.liquidity_before,
                x.amount_in,
                x.amount_out,
                x.fee_amount,
                x.crossed_initialized_tick
            ),
            (
                y.group,
                y.fee_rate,
                y.skip,
                y.target,
                y.next_price,
                y.liquidity_before,
                y.amount_in,
                y.amount_out,
                y.fee_amount,
                y.crossed_initialized_tick
            )
        );
    }
}

fn corpus() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "../../../test/contracts/orca-adaptive-swap.json"
    ))
    .unwrap()
}

struct Rng(u64);
impl Rng {
    fn n(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
}
fn log_amount(r: &mut Rng, cap: u64) -> u64 {
    let cap = cap.max(1);
    let e = (r.n() % 20) as u32;
    let base = 10u64.saturating_pow(e).min(cap);
    (base / 2 + r.n() % (base.max(2) / 2 + 1)).clamp(1, cap)
}
fn zero_reward() -> AdaptiveSwapReward {
    AdaptiveSwapReward {
        mint: [0; 32],
        vault: [0; 32],
        extension: [0; 32],
        emissions_per_second_x64: 0,
        growth_global_x64: 0,
    }
}
fn random_state(r: &mut Rng, direction: bool) -> (AdaptiveSwapState, AdaptiveExactInParams) {
    let spacing = [1u16, 2, 4, 8, 16, 32, 64, 128][(r.n() % 8) as usize];
    let span = 88i32 * i32::from(spacing);
    let tick = match r.n() % 10 {
        0 => MIN_TICK + 1 + (r.n() % 32) as i32,
        1 => MAX_TICK - 32 + (r.n() % 32) as i32,
        _ => MIN_TICK + (r.n() % (MAX_TICK - MIN_TICK - 1) as u64) as i32,
    }
    .clamp(MIN_TICK + 1, MAX_TICK - 1);
    let p0 = price(tick);
    let p1 = price(tick + 1);
    let current_price = if r.n() % 4 == 0 {
        p0
    } else {
        p0 + r.n() as u128 % (p1 - p0)
    };
    let current_array = (tick + if direction { 0 } else { i32::from(spacing) }).div_euclid(span);
    let global_min = MIN_TICK.div_euclid(span);
    let global_max_base = MAX_TICK.div_euclid(span);
    let max_count = 7u64
        .min((current_array - global_min + 1).max(1) as u64)
        .min((global_max_base - current_array + 1).max(1) as u64);
    let count = 1 + (r.n() % max_count) as i32;
    let global_max = global_max_base - count + 1;
    let first_min = global_min.max(current_array - count + 1);
    let first_max = global_max.min(current_array);
    let first = (current_array - (r.n() % count as u64) as i32).clamp(first_min, first_max);
    let first = first * span;
    let mut all_ticks = Vec::<(i32, i128, u128)>::new();
    let base_depth = 10u128.pow(3 + (r.n() % 16) as u32);
    let mut depths = vec![base_depth];
    for _ in 0..(count as usize * 4) {
        depths.push(if r.n() % 5 == 0 {
            0
        } else {
            base_depth.saturating_add(r.n() as u128 % 1000)
        });
    }
    let mut tick_index = 0usize;
    let mut arrays = Vec::new();
    for ai in 0..count {
        let start = first + ai * span;
        let mut ticks = Vec::new();
        let n = if r.n() % 5 == 0 {
            0
        } else {
            10 + (r.n() % 11) as usize
        };
        let mut offsets = BTreeSet::new();
        for _ in 0..n {
            offsets.insert(r.n() % 88);
        }
        for off in offsets {
            let tt = start + off as i32 * i32::from(spacing);
            if !(MIN_TICK..=MAX_TICK).contains(&tt) {
                continue;
            }
            let before = depths[tick_index.min(depths.len() - 1)];
            let after = depths[(tick_index + 1).min(depths.len() - 1)];
            tick_index = tick_index.saturating_add(1);
            let net = i128::try_from(after).unwrap() - i128::try_from(before).unwrap();
            let gross = before.max(after).max(1);
            all_ticks.push((tt, net, gross));
            ticks.push(AdaptiveSwapTick {
                tick: tt,
                liquidity_gross: gross,
                liquidity_net: net,
                fee_growth_outside_a: r.n() as u128,
                fee_growth_outside_b: r.n() as u128,
                reward_growths_outside: [0; 3],
            });
        }
        let mut bitmap = 0u128;
        for t in &ticks {
            bitmap |= 1u128 << ((t.tick - start) / i32::from(spacing));
        }
        arrays.push(AdaptiveSwapTickArray {
            whirlpool: [7; 32],
            start_tick_index: start,
            layout: "fixed".into(),
            initialized_bitmap: bitmap,
            ticks,
        });
    }
    let mut liquidity = depths[0];
    for (tt, net, _) in &all_ticks {
        if *tt <= tick {
            let next = i128::try_from(liquidity).unwrap() + *net;
            assert!(next >= 0);
            liquidity = next as u128;
        }
    }
    let control = match r.n() % 16 {
        0 => 0,
        1 => 99_999,
        _ => (r.n() % 100_000) as u32,
    };
    let reduction = match r.n() % 16 {
        0 => 0,
        1 => 9_999,
        _ => (r.n() % 10_000) as u16,
    };
    let group_choices: Vec<u16> = [1u16, 2, 4, 8, 16, 32, 64]
        .into_iter()
        .filter(|x| spacing % *x == 0)
        .collect();
    let group_size = group_choices[(r.n() % group_choices.len() as u64) as usize];
    let max_volatility_accumulator = 10u32
        .pow(3 + (r.n() % 6) as u32)
        .min(u32::MAX / u32::from(group_size));
    let constants = xone_protocol_math::orca_adaptive::AdaptiveFeeConstants {
        filter_period: 1 + (r.n() % 200) as u16,
        decay_period: 202,
        reduction_factor: reduction,
        adaptive_fee_control_factor: control,
        max_volatility_accumulator,
        tick_group_size: group_size,
        major_swap_threshold_ticks: spacing.max(1),
        reserved: [0; 16],
    };
    let maxv = constants.max_volatility_accumulator;
    let group_size = i32::from(constants.tick_group_size);
    let group = tick.div_euclid(group_size);
    let reference_group = (group + (r.n() % 41) as i32 - 20).clamp(
        (MIN_TICK - 1).div_euclid(group_size) + 1,
        MAX_TICK.div_euclid(group_size) - 1,
    );
    let info = AdaptiveFeeInfo {
        constants,
        variables: xone_protocol_math::orca_adaptive::AdaptiveFeeVariables {
            last_reference_update_timestamp: 1000,
            last_major_swap_timestamp: 1000 + r.n() % 5,
            volatility_reference: (r.n() % (u64::from(maxv) + 1)) as u32,
            tick_group_index_reference: reference_group,
            volatility_accumulator: (r.n() % (u64::from(maxv) + 1)) as u32,
            reserved: [0; 16],
        },
    };
    let timestamp = 1001 + r.n() % 2000;
    let s = AdaptiveSwapState {
        whirlpool: [7; 32],
        token_program: TOKEN.into(),
        tick_spacing: spacing,
        fee_rate: (r.n() % 60_001) as u16,
        protocol_fee_rate: (r.n() % 2_501) as u16,
        sqrt_price_x64: current_price,
        tick_current_index: tick,
        liquidity,
        fee_growth_global_a: u128::MAX - r.n() as u128,
        fee_growth_global_b: r.n() as u128,
        protocol_fee_owed_a: u64::MAX - r.n(),
        protocol_fee_owed_b: r.n(),
        reward_last_updated_timestamp: 1000,
        reward_infos: [zero_reward(), zero_reward(), zero_reward()],
        oracle: AdaptiveSwapOracle {
            whirlpool: [7; 32],
            trade_enable_timestamp: 0,
            adaptive_fee_info: info,
            reserved: vec![0; 128],
        },
        tick_arrays: arrays,
    };
    let cap = liquidity
        .saturating_mul(32)
        .min(u128::from(u64::MAX))
        .max(1);
    let amount = log_amount(r, cap.min(u128::from(u64::MAX)) as u64);
    let mut p = AdaptiveExactInParams {
        amount,
        a_to_b: direction,
        sqrt_price_limit: 0,
        timestamp,
        max_steps: 8192,
    };
    if r.n() % 2 == 1 {
        let dt = (1 + (r.n() % 8) as i32) * i32::from(spacing);
        let tt = (tick + if direction { -dt } else { dt }).clamp(MIN_TICK + 1, MAX_TICK - 1);
        p.sqrt_price_limit = price(tt);
    }
    (s, p)
}

fn dense_event_state(r: &mut Rng, left: bool) -> (AdaptiveSwapState, AdaptiveExactInParams) {
    // Seven contiguous arrays put the current price in the middle array. Every
    // initialized tick is represented in the bitmap. The first two ticks on the
    // active side deliberately take liquidity to zero and restore it, exercising
    // skip and zero-liquidity intervals while the remaining ticks make array and
    // multi-tick crossings deterministic.
    let (mut s, mut p) = random_state(r, left);
    let spacing = 64i32;
    let span = 88 * spacing;
    let l = 1_000_000_000_000_000_000u128;
    let starts: Vec<i32> = (-3..=3).map(|i| i * span).collect();
    s.tick_spacing = spacing as u16;
    s.tick_current_index = 0;
    s.sqrt_price_x64 = price(0);
    s.liquidity = l;
    s.tick_arrays = starts
        .iter()
        .map(|&start| {
            let mut ticks = Vec::with_capacity(88);
            let mut bitmap = 0u128;
            for off in 0..88i32 {
                let tick = start + off * spacing;
                // A left swap encounters -64 first, then -128. A right swap
                // encounters +64 first, then +128. The signed nets keep the
                // running liquidity non-negative in either direction.
                let net = 0i128;
                let gross = net.unsigned_abs().max(1);
                bitmap |= 1u128 << off;
                ticks.push(AdaptiveSwapTick {
                    tick,
                    liquidity_gross: gross,
                    liquidity_net: net,
                    fee_growth_outside_a: r.n() as u128,
                    fee_growth_outside_b: r.n() as u128,
                    reward_growths_outside: [0; 3],
                });
            }
            AdaptiveSwapTickArray {
                whirlpool: [7; 32],
                start_tick_index: start,
                layout: "fixed".into(),
                initialized_bitmap: bitmap,
                ticks,
            }
        })
        .collect();
    s.oracle.adaptive_fee_info.constants.tick_group_size = 8;
    s.oracle
        .adaptive_fee_info
        .constants
        .max_volatility_accumulator = 100_000;
    s.oracle
        .adaptive_fee_info
        .constants
        .adaptive_fee_control_factor = 99_999;
    s.oracle
        .adaptive_fee_info
        .variables
        .tick_group_index_reference = r.n() as i32 % 41 - 20;
    s.oracle.adaptive_fee_info.variables.volatility_reference = r.n() as u32 % 100_001;
    s.oracle.adaptive_fee_info.variables.volatility_accumulator = r.n() as u32 % 100_001;
    s.oracle
        .adaptive_fee_info
        .variables
        .last_reference_update_timestamp = 1000;
    s.oracle
        .adaptive_fee_info
        .variables
        .last_major_swap_timestamp = 1000;
    s.reward_last_updated_timestamp = 1000;
    p.a_to_b = left;
    // About two hundred initialized ticks are traversable with this amount,
    // which crosses an array boundary without exhausting all seven arrays.
    p.amount = 1_000_000_000_000_000_000u64 + r.n() % 1_000_000_000_000_000_000;
    p.sqrt_price_limit = 0;
    p.timestamp = 1001 + r.n() % 100;
    (s, p)
}

// Kept as a separate constructor so the event test can reserve a distinct
// state cohort for the zero-liquidity requirement. It deliberately shares the
// dense topology, while the RNG stream still makes every serialized state
// distinct.
fn zero_event_state(r: &mut Rng, left: bool) -> (AdaptiveSwapState, AdaptiveExactInParams) {
    let (mut s, mut p) = dense_event_state(r, left);
    s.fee_rate = 0;
    s.protocol_fee_rate = 0;
    s.oracle
        .adaptive_fee_info
        .constants
        .adaptive_fee_control_factor = 0;
    let tick = if left { -64 } else { 64 };
    let net = if left {
        s.liquidity as i128
    } else {
        -(s.liquidity as i128)
    };
    if let Some(t) = s.tick_arrays[3].ticks.iter_mut().find(|t| t.tick == tick) {
        t.liquidity_net = net;
        t.liquidity_gross = s.liquidity;
    }
    p.sqrt_price_limit = price(tick);
    p.amount = delta(
        s.sqrt_price_x64,
        p.sqrt_price_limit,
        s.liquidity,
        left,
        true,
    )
    .unwrap();
    (s, p)
}

fn partial_state(r: &mut Rng, left: bool) -> (AdaptiveSwapState, AdaptiveExactInParams) {
    let (mut s, mut p) = random_state(r, left);
    let spacing = 64u16;
    let span = 88 * i32::from(spacing);
    let tick = if left { MIN_TICK + 1 } else { MAX_TICK - 1 };
    let start = if left {
        MIN_TICK.div_euclid(span) * span
    } else {
        MAX_TICK.div_euclid(span) * span
    };
    s.tick_spacing = spacing;
    s.tick_current_index = tick;
    s.sqrt_price_x64 = price(tick);
    s.liquidity = 1_000_000;
    s.tick_arrays = vec![AdaptiveSwapTickArray {
        whirlpool: [7; 32],
        start_tick_index: start,
        layout: "fixed".into(),
        initialized_bitmap: 0,
        ticks: Vec::new(),
    }];
    p.a_to_b = left;
    p.amount = u64::MAX;
    p.sqrt_price_limit = 0;
    p.timestamp = 1001 + r.n() % 100;
    (s, p)
}

fn compare(
    s: &AdaptiveSwapState,
    p: AdaptiveExactInParams,
    exact_in: bool,
) -> Result<bool, String> {
    let rr = reference(s, p, exact_in);
    let aa = if exact_in {
        prod::quote_exact_in(s, p)
    } else {
        prod::quote_exact_out(s, p)
    };
    match (rr, aa) {
        (Ok(r), Ok(a)) => {
            same(&a, &r);
            Ok(true)
        }
        (Err(r), Err(a)) => {
            assert_eq!(r, a.0);
            Ok(false)
        }
        (r, a) => panic!("one-sided result ref={r:?} prod={a:?}"),
    }
}

#[test]
fn adaptive_fixture_cases_match_expected_and_reference() {
    let f = corpus();
    let mut n = 0;
    for c in f["cases"].as_array().unwrap() {
        let s: AdaptiveSwapState = serde_json::from_value(c["request"]["state"].clone()).unwrap();
        let p: AdaptiveExactInParams =
            serde_json::from_value(c["request"]["params"].clone()).unwrap();
        let rr = reference(&s, p, true).unwrap();
        let aa = prod::quote_exact_in(&s, p).unwrap();
        same(&aa, &rr);
        let mut v = serde_json::to_value(&aa).unwrap();
        v.as_object_mut().unwrap().remove("steps");
        assert_eq!(v, c["expected"], "{}", c["name"]);
        n += 1;
    }
    for c in f["failures"].as_array().unwrap() {
        let s: AdaptiveSwapState = serde_json::from_value(c["request"]["state"].clone()).unwrap();
        let p: AdaptiveExactInParams =
            serde_json::from_value(c["request"]["params"].clone()).unwrap();
        let fixture_error = c["expected"]["error"].as_str().unwrap();
        assert_eq!(
            fixture_error,
            "AnchorError { error_name: \"TickArraySequenceInvalidIndex\", error_code_number: 6038, error_msg: \"Invalid index for tick array sequence\", error_origin: None, compared_values: None }",
            "{}",
            c["name"]
        );
        assert_eq!(
            reference(&s, p, true).unwrap_err(),
            "ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED"
        );
        assert_eq!(
            prod::quote_exact_in(&s, p).unwrap_err().0,
            "ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED"
        );
        n += 1;
    }
    assert_eq!(n, 103);
}

#[test]
fn adaptive_fixture_sequences_match_reference_and_production() {
    let f = corpus();
    let mut trades_seen = 0;
    for sequence in f["sequences"].as_array().unwrap() {
        let mut state: AdaptiveSwapState =
            serde_json::from_value(sequence["initial_state"].clone()).unwrap();
        for trade in sequence["trades"].as_array().unwrap() {
            let p: AdaptiveExactInParams = serde_json::from_value(trade["params"].clone()).unwrap();
            let expected = reference(&state, p, true).unwrap();
            let actual = prod::quote_exact_in(&state, p).unwrap();
            same(&actual, &expected);
            let mut projection = serde_json::to_value(&actual).unwrap();
            projection.as_object_mut().unwrap().remove("steps");
            assert_eq!(projection, trade["expected"], "{}", sequence["name"]);
            state = actual.next_state;
            trades_seen += 1;
        }
    }
    assert_eq!(trades_seen, 12);
}

#[test]
fn adaptive_random_four_modes_and_limits() {
    let mut r = Rng(0x8e11);
    let mut counts = [0usize; 4];
    let mut multi = 0;
    let mut successes = 0;
    for i in 0..1600 {
        let dir = i % 2 == 0;
        let exact = i % 4 < 2;
        let (s, mut p) = if i % 4 == 0 {
            let (s, mut p) = dense_event_state(&mut r, dir);
            p.a_to_b = dir;
            p.amount = 1_000_000_000_000_000;
            (s, p)
        } else {
            random_state(&mut r, dir)
        };
        if i % 2 == 0 {
            if i % 4 != 0 {
                let cap = s.liquidity.saturating_mul(4).min(u128::from(u64::MAX)) as u64;
                p.amount = log_amount(&mut r, cap.max(1));
            }
            p.sqrt_price_limit = 0;
        } else {
            let distance = i32::from(s.tick_spacing);
            let target = (s.tick_current_index + if dir { -distance } else { distance })
                .clamp(MIN_TICK + 1, MAX_TICK - 1);
            p.sqrt_price_limit = price(target);
        }
        if compare(&s, p, exact).unwrap() {
            successes += 1;
            counts[(dir as usize) * 2 + (!exact as usize)] += 1;
            let q = match if exact {
                prod::quote_exact_in(&s, p)
            } else {
                prod::quote_exact_out(&s, p)
            } {
                Ok(q) => q,
                Err(e) => panic!("successful comparison became production error: {e}"),
            };
            multi += usize::from(q.steps.len() >= 2);
        }
    }
    eprintln!("mode_counts={counts:?} successes={successes} multi_step={multi}");
    assert!(counts.iter().all(|x| *x >= 200));
    assert!(multi * 100 >= 40 * successes);
}

#[test]
fn adaptive_state_event_counts_are_distinct() {
    let mut r = Rng(0x33aa);
    let mut seen3 = BTreeSet::new();
    let mut seen_array = BTreeSet::new();
    let mut seen_skip = BTreeSet::new();
    let mut seen_max = BTreeSet::new();
    let mut seen_fee = BTreeSet::new();
    let mut seen_zero = BTreeSet::new();
    let mut seen_limit = BTreeSet::new();
    let mut seen_tick_boundary = BTreeSet::new();
    let mut seen_group_boundary = BTreeSet::new();
    for i in 0..1800 {
        let (s, p) = if i < 40 {
            zero_event_state(&mut r, i % 2 == 0)
        } else if i < 240 {
            dense_event_state(&mut r, i % 2 == 0)
        } else {
            random_state(&mut r, true)
        };
        match (reference(&s, p, true), prod::quote_exact_in(&s, p)) {
            (Ok(expected), Ok(actual)) => {
                same(&actual, &expected);
                let key = serde_json::to_string(&s).unwrap();
                let cr = expected
                    .steps
                    .iter()
                    .filter(|x| x.crossed_initialized_tick)
                    .count();
                if cr >= 3 {
                    seen3.insert(key.clone());
                }
                if expected.steps.iter().any(|x| x.skip) {
                    seen_skip.insert(key.clone());
                }
                if expected.steps.iter().any(|x| x.fee_rate == 100_000) {
                    seen_fee.insert(key.clone());
                }
                if expected
                    .next_state
                    .oracle
                    .adaptive_fee_info
                    .variables
                    .volatility_accumulator
                    == expected
                        .next_state
                        .oracle
                        .adaptive_fee_info
                        .constants
                        .max_volatility_accumulator
                {
                    seen_max.insert(key.clone());
                }
                if expected
                    .steps
                    .iter()
                    .any(|step| step.liquidity_before == 0 || step.liquidity_after == 0)
                    || expected.next_state.liquidity == 0
                {
                    seen_zero.insert(key.clone());
                }
                if p.sqrt_price_limit != 0
                    && expected.next_state.sqrt_price_x64 == p.sqrt_price_limit
                    && expected.amount_remaining > 0
                {
                    seen_limit.insert(key.clone());
                }
                if expected.amount_remaining == 0 {
                    if expected
                        .steps
                        .last()
                        .is_some_and(|step| step.crossed_initialized_tick)
                    {
                        seen_tick_boundary.insert(key.clone());
                    }
                    let size = i32::from(s.oracle.adaptive_fee_info.constants.tick_group_size);
                    let at_group_boundary = [-1i32, 0, 1].into_iter().any(|offset| {
                        let tick = expected.next_state.tick_current_index + offset;
                        tick % size == 0 && expected.next_state.sqrt_price_x64 == price(tick)
                    });
                    if at_group_boundary {
                        seen_group_boundary.insert(key.clone());
                    }
                }
                if expected
                    .steps
                    .windows(2)
                    .any(|w| w[0].array_index != w[1].array_index)
                {
                    seen_array.insert(key);
                }
            }
            (Err(expected), Err(actual)) => assert_eq!(expected, actual.0),
            (expected, actual) => panic!("one-sided event result ref={expected:?} prod={actual:?}"),
        }
    }
    eprintln!(
        "event_counts three={} array={} tick={} group={} skip={} max={} fee={} zero={} limit={}",
        seen3.len(),
        seen_array.len(),
        seen_tick_boundary.len(),
        seen_group_boundary.len(),
        seen_skip.len(),
        seen_max.len(),
        seen_fee.len(),
        seen_zero.len(),
        seen_limit.len()
    );
    assert!(seen3.len() >= 50);
    assert!(seen_array.len() >= 50);
    assert!(seen_tick_boundary.len() >= 20);
    assert!(seen_group_boundary.len() >= 20);
    assert!(seen_skip.len() >= 100);
    assert!(seen_max.len() >= 30);
    assert!(seen_fee.len() >= 20);
    assert!(seen_zero.len() >= 20);
    assert!(seen_limit.len() >= 50);
}

#[test]
fn adaptive_time_branches_and_sequences() {
    let mut r = Rng(0x7711);
    let mut b = [0usize; 4];
    for _ in 0..300 {
        let (mut s, mut p) = random_state(&mut r, true);
        let f = 1 + (r.n() % 100) as u16;
        let d = f + 1 + (r.n() % 200) as u16;
        s.oracle.adaptive_fee_info.constants.filter_period = f;
        s.oracle.adaptive_fee_info.constants.decay_period = d;
        s.oracle
            .adaptive_fee_info
            .variables
            .last_reference_update_timestamp = 1000;
        s.oracle
            .adaptive_fee_info
            .variables
            .last_major_swap_timestamp = 1000;
        s.reward_last_updated_timestamp = 1000;
        // Keep the temporal branch independent from depth and array proof
        // exhaustion. A one-unit quote still executes the fee-manager update.
        p.amount = 1;
        p.sqrt_price_limit = 0;
        let k = r.n() % 4;
        p.timestamp = 1000
            + if k == 0 {
                u64::from(f - 1)
            } else if k == 1 {
                u64::from(f)
            } else if k == 2 {
                u64::from(d.saturating_sub(1 + (r.n() % 2) as u16)) + (r.n() % 3)
            } else {
                3600 + r.n() % 2
            };
        match (reference(&s, p, true), prod::quote_exact_in(&s, p)) {
            (Ok(expected), Ok(actual)) => same(&actual, &expected),
            (Err(expected), Err(actual)) => assert_eq!(expected, actual.0),
            (expected, actual) => panic!("time branch one-sided ref={expected:?} prod={actual:?}"),
        }
        b[k as usize] += 1;
    }
    eprintln!("time_branches={b:?}");
    assert!(b.iter().all(|x| *x >= 50));
    let mut major_updated = 0;
    let mut major_kept = 0;
    for i in 0..160 {
        let (s, mut p) = random_state(&mut r, i % 2 == 0);
        p.timestamp = 2000 + i as u64;
        if i < 100 {
            let tick = (s.tick_current_index
                + if p.a_to_b { -10 } else { 10 } * i32::from(s.tick_spacing))
            .clamp(MIN_TICK + 1, MAX_TICK - 1);
            p.sqrt_price_limit = price(tick);
            p.amount = (s.liquidity / 2).min(1_000_000_000).max(1) as u64;
        } else {
            p.sqrt_price_limit = 0;
            p.amount = 1;
        }
        match (reference(&s, p, true), prod::quote_exact_in(&s, p)) {
            (Ok(expected), Ok(actual)) => {
                same(&actual, &expected);
                if expected
                    .next_state
                    .oracle
                    .adaptive_fee_info
                    .variables
                    .last_major_swap_timestamp
                    == p.timestamp
                {
                    major_updated += 1;
                } else {
                    major_kept += 1;
                }
            }
            (Err(expected), Err(actual)) => assert_eq!(expected, actual.0),
            (expected, actual) => panic!("major one-sided result ref={expected:?} prod={actual:?}"),
        }
    }
    eprintln!("major_counts updated={major_updated} kept={major_kept}");
    assert!(major_updated >= 30);
    assert!(major_kept >= 30);
    let mut groups = 0;
    let mut complete_groups = 0;
    let mut attempts = 0;
    while complete_groups < 100 {
        attempts += 1;
        assert!(attempts < 1000, "unable to construct 100 continuous groups");
        let dir = r.n() & 1 == 0;
        let (s, mut p) = random_state(&mut r, dir);
        let cap = (s.liquidity / 100).min(1_000_000).max(1) as u64;
        p.amount = log_amount(&mut r, cap);
        p.sqrt_price_limit = price(
            (s.tick_current_index
                + if p.a_to_b {
                    -i32::from(s.tick_spacing)
                } else {
                    i32::from(s.tick_spacing)
                })
            .clamp(MIN_TICK, MAX_TICK),
        );
        let mut ps = s.clone();
        let mut pr = s.clone();
        let trades = 3 + (r.n() % 3) as usize;
        let mut complete = true;
        for _ in 0..trades {
            let exact = r.n() & 1 == 0;
            match (
                reference(&pr, p, exact),
                if exact {
                    prod::quote_exact_in(&ps, p)
                } else {
                    prod::quote_exact_out(&ps, p)
                },
            ) {
                (Ok(rr), Ok(a)) => {
                    same(&a, &rr);
                    ps = a.next_state;
                    pr = rr.next_state;
                    groups += 1;
                }
                (Err(rr), Err(a)) => {
                    assert_eq!(rr, a.0);
                    complete = false;
                    break;
                }
                (rr, a) => panic!("sequence one-sided result ref={rr:?} prod={a:?}"),
            }
            p.a_to_b = r.n() & 1 == 0;
            let cap = (pr.liquidity / 10).min(1_000_000_000).max(1) as u64;
            p.amount = log_amount(&mut r, cap);
            let step = i32::from(pr.tick_spacing);
            let target = (pr.tick_current_index + if p.a_to_b { -step } else { step })
                .clamp(MIN_TICK, MAX_TICK);
            p.sqrt_price_limit = price(target);
            p.timestamp += 1 + r.n() % 20;
        }
        if complete {
            complete_groups += 1;
        }
    }
    assert!(groups >= 300);
}

#[test]
fn adaptive_reference_age_boundaries_and_elapsed_branches() {
    let mut r = Rng(0x6a91_3600);
    let ages = [3599u64, 3600, 3601];
    let mut counts = [[[0usize; 4]; 3]; 3];
    for (age_index, age) in ages.into_iter().enumerate() {
        for elapsed_index in 0..3 {
            for mode in 0..4 {
                while counts[age_index][elapsed_index][mode] < 20 {
                    let direction = mode / 2 == 0;
                    let exact_in = mode % 2 == 0;
                    let (mut s, mut p) = random_state(&mut r, direction);
                    let filter = 20 + (r.n() % 80) as u16;
                    let decay = filter + 40 + (r.n() % 160) as u16;
                    s.oracle.adaptive_fee_info.constants.filter_period = filter;
                    s.oracle.adaptive_fee_info.constants.decay_period = decay;
                    s.oracle
                        .adaptive_fee_info
                        .constants
                        .adaptive_fee_control_factor = 0;
                    s.fee_rate = 1000;
                    s.protocol_fee_rate = 0;
                    s.liquidity = s.liquidity.max(1_000_000);
                    let elapsed = match elapsed_index {
                        0 => u64::from(filter - 1),
                        1 => u64::from(filter + (r.n() % u64::from(decay - filter)) as u16),
                        _ => u64::from(decay),
                    };
                    let timestamp = 1000 + age;
                    s.oracle
                        .adaptive_fee_info
                        .variables
                        .last_reference_update_timestamp = 1000;
                    s.oracle
                        .adaptive_fee_info
                        .variables
                        .last_major_swap_timestamp = timestamp - elapsed;
                    s.reward_last_updated_timestamp = 1000;
                    p.timestamp = timestamp;
                    p.amount = 1;
                    let step = i32::from(s.tick_spacing);
                    let target = (s.tick_current_index + if direction { -step } else { step })
                        .clamp(MIN_TICK, MAX_TICK);
                    p.sqrt_price_limit = price(target);
                    let compared = compare(&s, p, exact_in).unwrap();
                    if !compared {
                        let rr = reference(&s, p, exact_in);
                        let aa = if exact_in {
                            prod::quote_exact_in(&s, p)
                        } else {
                            prod::quote_exact_out(&s, p)
                        };
                        match (rr, aa) {
                            (Err(expected), Err(actual)) => assert_eq!(expected, actual.0),
                            (expected, actual) => {
                                panic!("one-sided age-boundary result ref={expected:?} prod={actual:?}")
                            }
                        }
                        continue;
                    }
                    counts[age_index][elapsed_index][mode] += 1;
                }
            }
        }
    }
    eprintln!("reference_age_counts={counts:?}");
    for age in counts {
        for elapsed in age {
            assert!(elapsed.iter().all(|count| *count >= 20));
        }
    }
}

#[test]
fn adaptive_rejections_exact_codes() {
    let mut r = Rng(0x9911);
    let mut cases: Vec<(AdaptiveSwapState, AdaptiveExactInParams, &'static str, bool)> = Vec::new();
    for _ in 0..10 {
        let dir = r.n() & 1 == 0;
        let (s, mut p) = random_state(&mut r, dir);
        p.amount = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ZERO_AMOUNT", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.trade_enable_timestamp = p.timestamp + 1;
        cases.push((s, p, "ORCA_ADAPTIVE_TRADE_NOT_ENABLED", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.filter_period = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle
            .adaptive_fee_info
            .variables
            .last_major_swap_timestamp = p.timestamp + 100;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_TIMESTAMP", true));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_arrays.clear();
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ARRAY_PROOF", true));
        let (s, mut p) = random_state(&mut r, true);
        p.max_steps = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT", true));
        let (s, mut p) = random_state(&mut r, true);
        p.sqrt_price_limit = s.sqrt_price_x64;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_PRICE_LIMIT", true));
        let left = r.n() & 1 == 0;
        let (s, p) = partial_state(&mut r, left);
        cases.push((s, p, "ORCA_ADAPTIVE_PARTIAL_FILL_UNSUPPORTED", false));
    }
    // Each validation predicate gets its own ten-state cohort. The mutation
    // is limited to that predicate, while all other account fields remain a
    // fresh legal randomized state.
    for _ in 0..10 {
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.filter_period = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.decay_period =
            s.oracle.adaptive_fee_info.constants.filter_period;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle
            .adaptive_fee_info
            .constants
            .adaptive_fee_control_factor = 100_000;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = loop {
            let candidate = random_state(&mut r, true);
            if candidate
                .0
                .oracle
                .adaptive_fee_info
                .constants
                .tick_group_size
                > 1
            {
                break candidate;
            }
        };
        let g = u64::from(s.oracle.adaptive_fee_info.constants.tick_group_size);
        s.oracle
            .adaptive_fee_info
            .constants
            .max_volatility_accumulator = (u64::from(u32::MAX) / g + 1) as u32;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.reduction_factor = 10_000;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.tick_group_size = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.constants.tick_group_size = s.tick_spacing + 1;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = loop {
            let candidate = random_state(&mut r, true);
            if candidate.0.tick_spacing >= 4 {
                break candidate;
            }
        };
        s.oracle.adaptive_fee_info.constants.tick_group_size = 3;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle
            .adaptive_fee_info
            .constants
            .major_swap_threshold_ticks = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle
            .adaptive_fee_info
            .constants
            .major_swap_threshold_ticks = s.tick_spacing.saturating_mul(88).saturating_add(1);
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_CONSTANTS", true));
    }
    for _ in 0..10 {
        let (mut s, p) = random_state(&mut r, true);
        s.token_program = "unsupported-token-program".into();
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_TOKEN_PROGRAM_UNSUPPORTED", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.whirlpool = [0; 32];
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ORACLE_BINDING", true));
        let (mut s, p) = random_state(&mut r, true);
        s.reward_infos[0].mint = [3; 32];
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_REWARDS_UNSUPPORTED", true));
        let (s, mut p) = random_state(&mut r, true);
        p.timestamp = s.reward_last_updated_timestamp.saturating_sub(1);
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_REWARD_TIMESTAMP", true));
        let (mut s, p) = random_state(&mut r, true);
        s.fee_rate = 60_001;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT", true));
        let (mut s, p) = random_state(&mut r, true);
        s.protocol_fee_rate = 2_501;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT", true));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_spacing = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT", true));
        let (s, mut p) = random_state(&mut r, true);
        p.max_steps = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_INVALID_CONTEXT", true));
        let (mut s, p) = random_state(&mut r, true);
        s.sqrt_price_x64 = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_PRICE", true));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_current_index += 1;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_TICK_PRICE", true));
    }
    for _ in 0..10 {
        let (mut s, p) = random_state(&mut r, true);
        s.tick_arrays[0].layout = "sparse".into();
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ARRAY_LAYOUT_UNSUPPORTED", true));
        let (mut s, p) = random_state(&mut r, true);
        if let Some(t) = s.tick_arrays[0].ticks.first_mut() {
            t.liquidity_gross = 0;
        } else {
            let start = s.tick_arrays[0].start_tick_index;
            s.tick_arrays[0].ticks.push(AdaptiveSwapTick {
                tick: start,
                liquidity_gross: 0,
                liquidity_net: 0,
                fee_growth_outside_a: 0,
                fee_growth_outside_b: 0,
                reward_growths_outside: [0; 3],
            });
        }
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_TICK_PROOF", true));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_arrays[0].initialized_bitmap ^= 1;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_BITMAP", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle.adaptive_fee_info.variables.volatility_reference = s
            .oracle
            .adaptive_fee_info
            .constants
            .max_volatility_accumulator
            .saturating_add(1);
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_STATE", true));
        let (mut s, mut p) = random_state(&mut r, true);
        let only = s.tick_arrays[0].clone();
        let span = 88 * i32::from(s.tick_spacing);
        let outside = if only.start_tick_index > MIN_TICK {
            only.start_tick_index - 1
        } else {
            only.start_tick_index + span
        };
        s.tick_arrays = vec![only];
        s.tick_current_index = outside;
        s.sqrt_price_x64 = price(s.tick_current_index);
        p.sqrt_price_limit = 0;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ARRAY_SEARCH", true));
        let (s, mut p) = dense_event_state(&mut r, true);
        p.max_steps = 1;
        p.amount = u64::MAX;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_STEP_BUDGET", true));
        let (s, mut p) = partial_state(&mut r, true);
        p.amount = u64::MAX;
        cases.push((s, p, "ORCA_ADAPTIVE_PARTIAL_FILL_UNSUPPORTED", false));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_arrays.clear();
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ARRAY_PROOF", true));
        let (mut s, p) = random_state(&mut r, true);
        s.tick_arrays[0].start_tick_index += s.tick_spacing as i32;
        cases.push((s, p, "ORCA_ADAPTIVE_SWAP_ARRAY_PROOF", true));
        let (mut s, p) = random_state(&mut r, true);
        s.oracle
            .adaptive_fee_info
            .variables
            .last_major_swap_timestamp = p.timestamp + 100;
        cases.push((s, p, "ORCA_ADAPTIVE_INVALID_TIMESTAMP", true));
    }
    for (index, (s, p, expected, exact_in)) in cases.into_iter().enumerate() {
        let rr = reference(&s, p, exact_in);
        let aa = if exact_in {
            prod::quote_exact_in(&s, p)
        } else {
            prod::quote_exact_out(&s, p)
        };
        match (rr, aa) {
            (Err(a), Err(b)) => {
                assert_eq!(a, expected);
                assert_eq!(a, b.0, "rejection case index {index} expected {expected}");
            }
            (a, b) => panic!("rejection one-sided expected={expected} ref={a:?} prod={b:?}"),
        }
    }
}
