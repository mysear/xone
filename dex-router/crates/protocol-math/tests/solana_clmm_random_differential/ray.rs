//! Integer ledger for Raydium 6d7a0f82. Build an ordered itinerary from the
//! proof rather than walking bitmap words. Only exhaustion needs to look for
//! set bits beyond the proof. The original native wrapper in
//! integration/tools/reference/raydium-clmm/src/lib.rs supplies the rules for
//! the Clock, checked SPL debits, and the two FIFO buckets at a tick.
use super::{amount, ceil, position, price, step, tick_at, Rng, Step};
use num_bigint::BigUint as N;
use num_traits::Zero;
use sha2::{Digest, Sha256};
use xone_domain::raydium_clmm::{
    RaydiumCLMMDynamicFee as Dynamic, RaydiumCLMMLimitOrders as Orders, RaydiumCLMMState as State,
    RaydiumCLMMTick as Tick,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_protocol_math::Swap;

#[path = "ray_cases.rs"]
mod cases;

const MAX: i32 = 443636;
const Q: u128 = 1u128 << 64;
const PPM: u32 = 1_000_000;
const PROGRAM: &str = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
const ARITH: &str = "RAYCLMM_ARITHMETIC";

fn small(x: N) -> Result<u64> {
    u64::try_from(x).map_err(|_| err(ARITH))
}
fn wide(x: &Amount) -> u128 {
    u128::try_from(&x.0).unwrap()
}
fn add(a: u64, b: u64) -> Result<u64> {
    a.checked_add(b).ok_or_else(|| err(ARITH))
}
fn gross_amm(net: u64, rate: u32) -> Result<u64> {
    small(ceil(N::from(net) * N::from(PPM), N::from(PPM - rate)))
}
fn bytes(id: &str) -> Vec<u8> {
    bs58::decode(id).into_vec().unwrap()
}

fn pda(parts: &[&[u8]]) -> (String, u32) {
    let mut h = Sha256::new();
    for part in parts {
        h.update(part);
    }
    let program = bytes(PROGRAM);
    for bump in (0..=255u8).rev() {
        let raw: [u8; 32] = h
            .clone()
            .chain_update([bump])
            .chain_update(&program)
            .chain_update(b"ProgramDerivedAddress")
            .finalize()
            .into();
        if curve25519_dalek::edwards::CompressedEdwardsY(raw)
            .decompress()
            .is_none()
        {
            return (bs58::encode(raw).into_string(), u32::from(bump));
        }
    }
    panic!("no off-curve address")
}
fn identity(p: &Pool, seed: u32) -> (String, u32) {
    let seed = (seed as u16).to_le_bytes();
    pda(&[
        b"pool",
        &bytes(&p.raydium_clmm.as_ref().unwrap().amm_config),
        &bytes(&p.token0),
        &bytes(&p.token1),
        if seed == [0, 0] { &[] } else { &seed },
    ])
}

// Original extension layout, including the low-to-high ordering *within*
// each negative block of 512 arrays (see reference src/bitmap.rs).
fn bit_position(index: i32) -> (i32, usize, u64) {
    let bank = index.div_euclid(512);
    let side = if bank < -1 {
        -1
    } else if bank > 0 {
        1
    } else {
        0
    };
    let group = match side {
        -1 => -bank - 2,
        1 => bank - 1,
        _ => bank + 1,
    };
    (
        (side),
        (group * 8 + index.rem_euclid(512) / 64) as usize,
        1 << index.rem_euclid(64),
    )
}
fn marked(s: &State, index: i32) -> bool {
    let (side, word, mask) = bit_position(index);
    let bits = match side {
        -1 => &s.bitmap_extension.as_ref().unwrap().negative,
        1 => &s.bitmap_extension.as_ref().unwrap().positive,
        _ => &s.bitmap,
    };
    bits[word] & mask != 0
}
fn toggle(s: &mut State, index: i32) {
    let (side, word, mask) = bit_position(index);
    let bits = match side {
        -1 => &mut s.bitmap_extension.as_mut().unwrap().negative,
        1 => &mut s.bitmap_extension.as_mut().unwrap().positive,
        _ => &mut s.bitmap,
    };
    bits[word] ^= mask;
}
fn open(t: &Tick) -> bool {
    !t.liquidity_gross.0.is_zero()
        || t.limit_orders
            .as_ref()
            .is_some_and(|o| o.orders_amount != 0 || o.part_filled_orders_remaining != 0)
}

// Malformed proof and identity probes in the pinned native corpora must be
// rejected independently, before doing arithmetic on the supplied state.
fn admission(p: &Pool, check_address: bool) -> Result<()> {
    let kind = p.protocol.strip_prefix("raydium-clmm-").unwrap_or("");
    if !matches!(
        kind,
        "static"
            | "token-fee"
            | "dynamic"
            | "rewards"
            | "bitmap"
            | "custom-seed"
            | "limit-orders"
            | "advanced"
    ) {
        return Err(err("RAYCLMM_SWAP_PROFILE_UNSUPPORTED"));
    }
    let s = p
        .raydium_clmm
        .as_ref()
        .ok_or_else(|| err("RAYCLMM_STATE_REQUIRED"))?;
    if s.open_time >= s.bank_unix_timestamp
        || s.bank_unix_timestamp > u32::MAX as u64
        || s.seed_index > 65535
        || s.max_steps == 0
        || s.max_steps > 8192
        || s.program_id != PROGRAM
        || s.collect_fee_on > 2
    {
        return Err(err("RAYCLMM_STATE_PARAMETERS"));
    }
    if let Some(d) = &s.dynamic_fee {
        if d.filter_period == 0
            || d.decay_period <= d.filter_period
            || d.reduction_factor == 0
            || d.reduction_factor >= 10000
            || !(1..100000).contains(&d.dynamic_fee_control)
            || d.volatility_reference > d.max_volatility_accumulator
            || d.volatility_accumulator > d.max_volatility_accumulator
            || d.max_volatility_accumulator > u32::MAX / s.tick_spacing
        {
            return Err(err("RAYCLMM_DYNAMIC_PARAMETERS"));
        }
    }
    if s.bitmap_extension
        .as_ref()
        .is_some_and(|e| e.positive.len() != 112 || e.negative.len() != 112)
    {
        return Err(err("RAYCLMM_EXTENSION_WIDTH"));
    }
    let span = s.tick_spacing as i32 * 60;
    for a in &s.tick_arrays {
        let idx = a.start_tick_index / span;
        if s.bitmap_extension.is_none() && !(-512..512).contains(&idx) {
            return Err(err("RAYCLMM_ARRAY_SEQUENCE"));
        }
        if marked(s, idx) != a.ticks.iter().any(open) {
            return Err(err("RAYCLMM_BITMAP_PROOF"));
        }
        for o in a.ticks.iter().filter_map(|t| t.limit_orders.as_ref()) {
            if o.orders_amount > u64::MAX - o.part_filled_orders_remaining
                || o.unfilled_ratio_x64.0 > N::from(Q)
                || o.part_filled_orders_remaining != 0 && o.order_phase == 0
            {
                return Err(err("RAYCLMM_LIMIT_ORDER_STATE"));
            }
        }
    }
    if !matches!(kind, "limit-orders" | "advanced")
        && s.tick_arrays
            .iter()
            .flat_map(|a| &a.ticks)
            .any(|t| t.limit_orders.is_some())
    {
        return Err(err("RAYCLMM_LIMIT_ORDER_PROFILE"));
    }
    if matches!(kind, "advanced" | "rewards") != (s.reward_infos.len() == 3) {
        return Err(err("RAYCLMM_REWARD_PROFILE"));
    }
    if matches!(kind, "bitmap" | "custom-seed" | "dynamic" | "advanced")
        != s.bitmap_extension.is_some()
    {
        return Err(err("RAYCLMM_EXTENSION_PROFILE"));
    }
    if !matches!(kind, "dynamic" | "advanced") && ((kind == "custom-seed") != (s.seed_index > 0)) {
        return Err(err("RAYCLMM_SEED_PROFILE"));
    }
    if (kind == "dynamic" && s.dynamic_fee.is_none())
        || (!matches!(kind, "dynamic" | "advanced") && s.dynamic_fee.is_some())
    {
        return Err(err("RAYCLMM_DYNAMIC_PROFILE"));
    }
    if p.adapter_version != format!("raydium-clmm/6d7a0f82-spl-{kind}-1")
        || (kind == "token-fee" && s.collect_fee_on == 0)
        || matches!(kind, "rewards" | "static") && s.collect_fee_on != 0
    {
        return Err(err("RAYCLMM_POOL_IDENTITY"));
    }
    // Random states are built with these addresses. Re-derive them when
    // reading external bitmaps and custom-seed identity vectors.
    if check_address {
        let key = bytes(&p.pool_id);
        if kind == "custom-seed" {
            if identity(p, s.seed_index) != (p.pool_id.clone(), s.pool_bump) {
                return Err(err("RAYCLMM_POOL_PDA"));
            }
            if pda(&[b"pool_vault", &key, &bytes(&p.token0)]).0 != s.vault0
                || pda(&[b"pool_vault", &key, &bytes(&p.token1)]).0 != s.vault1
                || pda(&[b"observation", &key]).0 != s.observation
            {
                return Err(err("RAYCLMM_DEPENDENCY_PDA"));
            }
            for a in &s.tick_arrays {
                if pda(&[b"tick_array", &key, &a.start_tick_index.to_be_bytes()]).0 != a.address {
                    return Err(err("RAYCLMM_ARRAY_PDA"));
                }
            }
        }
        if let Some(ext) = &s.bitmap_extension {
            if pda(&[b"pool_tick_array_bitmap_extension", &key]).0 != ext.address {
                return Err(err("RAYCLMM_EXTENSION_PDA"));
            }
        }
    }
    Ok(())
}

fn exhausted(s: &State, left: bool) -> xone_domain::Error {
    let span = s.tick_spacing as i32 * 60;
    let mut index = if left {
        s.tick_arrays.first().unwrap()
    } else {
        s.tick_arrays.last().unwrap()
    }
    .start_tick_index
        / span;
    let ext = s.bitmap_extension.is_some();
    let lo = if ext { (-MAX).div_euclid(span) } else { -512 };
    let hi = if ext { MAX / span } else { 511 };
    loop {
        index += if left { -1 } else { 1 };
        if !(lo..=hi).contains(&index) {
            return err(if ext || s.tick_spacing >= 15 {
                "RAYCLMM_INSUFFICIENT_LIQUIDITY"
            } else {
                "RAYCLMM_BITMAP_EXTENSION_REQUIRED"
            });
        }
        if marked(s, index) {
            return err("RAYCLMM_ARRAY_UNPROVEN");
        }
    }
}

fn update_clock(s: &mut State, old: i32) {
    if s.tick_current == old {
        return;
    }
    let now = s.bank_unix_timestamp as u32;
    let index = s.observation_index as usize;
    let last = &s.observations[index];
    let age = now.saturating_sub(last.block_timestamp);
    let (slot, total) = match (s.observation_initialized, age) {
        (false, _) => (index, 0),
        (_, 0..=14) => return,
        _ => (
            (index + 1) % 100,
            last.tick_cumulative
                .wrapping_add(i64::from(age) * i64::from(old)),
        ),
    };
    s.observation_initialized = true;
    s.observation_index = slot as u32;
    s.observations[slot].block_timestamp = now;
    s.observations[slot].tick_cumulative = total;
}

// DynamicFeeInfo reference and reduction operate only once at swap entry.
// The accumulator for group k is a function of the frozen reference, never
// an increment on top of the previous group's accumulator.
fn begin(d: &mut Dynamic, group: i32, now: u64) {
    let elapsed = now.saturating_sub(d.last_update_timestamp);
    if elapsed >= u64::from(d.filter_period) {
        d.last_update_timestamp = now;
        d.tick_spacing_index_reference = group;
        d.volatility_reference = if elapsed >= u64::from(d.decay_period) {
            0
        } else {
            (u64::from(d.volatility_accumulator) * u64::from(d.reduction_factor) / 10000) as u32
        };
    }
}
fn volatility(d: &mut Dynamic, group: i32) {
    let movement = group.abs_diff(d.tick_spacing_index_reference);
    d.volatility_accumulator = (u64::from(movement) * 10000 + u64::from(d.volatility_reference))
        .min(u64::from(d.max_volatility_accumulator)) as u32;
}
fn ppm(d: &mut Dynamic, group: i32, spacing: u32, base: u32) -> u32 {
    volatility(d, group);
    let distance = N::from(d.volatility_accumulator) * spacing;
    let extra = ceil(
        distance.pow(2) * d.dynamic_fee_control,
        N::from(10_000_000_000_000u64),
    );
    (extra + base).min(100_000u32.into()).try_into().unwrap()
}

fn net(n: u64, r: u32) -> u64 {
    (u128::from(n) * u128::from(PPM - r) / u128::from(PPM)) as u64
}
// TickState::match_limit_order. Quote a single atomic price rounded in
// favour of resting orders. The older partially-filled phase has priority;
// only the residual may open a new phase and reset the ratio denominator.
fn fill(
    o: &mut Orders,
    budget: u64,
    p: u128,
    rate: u32,
    left: bool,
    exact_in: bool,
    on_input: bool,
) -> Result<Step> {
    let supply = add(o.orders_amount, o.part_filled_orders_remaining)?;
    let square = N::from(p).pow(2);
    let (a, b) = if left {
        (square >> 64usize, N::from(Q))
    } else {
        (N::from(Q), ceil(square, Q.into()))
    };
    let cost = |n: u64| small(ceil(N::from(n) * &b, a.clone()));
    let input_rate = if on_input { rate } else { 0 };
    let output_rate = rate - input_rate;
    let (debit, raw) = if exact_in {
        let demand = N::from(net(budget, input_rate)) * &a / &b;
        if demand.bits() > 128 {
            return Err(err(ARITH));
        }
        if demand > N::from(supply) {
            (gross_amm(cost(supply)?, input_rate)?, supply)
        } else {
            (budget, small(demand)?)
        }
    } else {
        let raw = gross_amm(budget.min(supply), output_rate)?.min(supply);
        (gross_amm(cost(raw)?, input_rate)?, raw)
    };
    let old = o.part_filled_orders_remaining;
    if raw > old {
        let remaining = supply - raw;
        o.order_phase = o.order_phase.saturating_add(1);
        o.part_filled_orders_remaining = remaining;
        o.unfilled_ratio_x64 = amount((N::from(remaining) << 64usize) / o.orders_amount);
        o.orders_amount = 0;
    } else if raw > 0 {
        o.part_filled_orders_remaining -= raw;
        o.unfilled_ratio_x64.0 = (&o.unfilled_ratio_x64.0 * (old - raw)) / old;
    }
    let out = net(raw, output_rate);
    let fee = if on_input {
        debit - net(debit, input_rate)
    } else {
        raw - out
    };
    Ok(Step {
        paid: debit,
        out,
        fee,
        price: p,
    })
}

struct Book {
    left: bool,
    exact_in: bool,
    token0: bool,
    demand: u64,
    input: u64,
    output: u64,
    protocol: u64,
    fund: u64,
    capped: bool,
}

impl Book {
    fn apply(&mut self, s: &mut State, x: Step, l: u128) -> Result<()> {
        self.input = add(self.input, x.paid)?;
        self.output = add(self.output, x.out)?;
        self.demand = self
            .demand
            .checked_sub(if self.exact_in { x.paid } else { x.out })
            .ok_or_else(|| err(ARITH))?;
        let share = |r: u32| (u128::from(r) * u128::from(x.fee) / u128::from(PPM)) as u64;
        let protocol = share(s.protocol_fee_rate);
        let fund = share(s.fund_fee_rate);
        self.fund = add(self.fund, fund)?;
        self.protocol = add(self.protocol, if l == 0 { x.fee - fund } else { protocol })?;
        if l > 0 {
            let growth = if self.token0 {
                &mut s.fee_growth_global0
            } else {
                &mut s.fee_growth_global1
            };
            let earned = (u128::from(x.fee - fund - protocol) << 64) / l;
            *growth = amount(wide(growth).wrapping_add(earned));
        }
        Ok(())
    }
    fn settle(self, s: &mut State) -> Result<()> {
        let (protocol, fund) = if self.token0 {
            (&mut s.protocol_fees0, &mut s.fund_fees0)
        } else {
            (&mut s.protocol_fees1, &mut s.fund_fees1)
        };
        *protocol = add(*protocol, self.protocol)?;
        *fund = add(*fund, self.fund)?;
        let (credit, debit) = if self.left {
            (&mut s.raw_vault0, &mut s.raw_vault1)
        } else {
            (&mut s.raw_vault1, &mut s.raw_vault0)
        };
        *credit = add(*credit, self.input)?;
        *debit = debit.checked_sub(self.output).ok_or_else(|| err(ARITH))?;
        Ok(())
    }
}

fn cross(s: &mut State, i: usize, j: usize, left: bool, l: &mut u128) -> Result<()> {
    let rewards = s.reward_infos.clone();
    let (tick, start, pending) = {
        let a = &mut s.tick_arrays[i];
        a.recent_epoch = s.bank_epoch;
        let t = &mut a.ticks[j];
        let pending = t
            .limit_orders
            .as_ref()
            .is_some_and(|o| o.part_filled_orders_remaining != 0 || o.orders_amount != 0);
        if !pending && !t.liquidity_gross.0.is_zero() {
            let delta = t.liquidity_net.parse::<i128>().unwrap();
            *l = if (delta > 0) == left {
                l.checked_sub(delta.unsigned_abs())
            } else {
                l.checked_add(delta.unsigned_abs())
            }
            .ok_or_else(|| err(ARITH))?;
            t.fee_growth_outside0 =
                amount(wide(&s.fee_growth_global0).wrapping_sub(wide(&t.fee_growth_outside0)));
            t.fee_growth_outside1 =
                amount(wide(&s.fee_growth_global1).wrapping_sub(wide(&t.fee_growth_outside1)));
            position::cross_reward_growths(&rewards, &mut t.reward_growths_outside).map_err(err)?;
        }
        (t.tick, a.start_tick_index, pending)
    };
    let empty = !s.tick_arrays[i].ticks.iter().any(open);
    s.tick_current = tick - i32::from(left != pending);
    let idx = start / (60 * s.tick_spacing as i32);
    if empty {
        toggle(s, idx);
    }
    Ok(())
}

// Accumulate the same ordered set of fully funded segments to measure
// capacity. This path stops at proof exhaustion, with no probes to the SUT.
fn walk(s: &mut State, left: bool, exact_in: bool, n: u64, capacity: bool) -> Result<Book> {
    let old = s.tick_current;
    let spacing = s.tick_spacing as i32;
    let mut group = old.div_euclid(spacing);
    let sign = if left { -1 } else { 1 };
    let mut p = wide(&s.sqrt_price_x64);
    let mut l = wide(&s.liquidity);
    let limit = if left {
        price(true, -MAX) + 1
    } else {
        price(true, MAX) - 1
    };
    let token0 = match s.collect_fee_on {
        0 => left,
        1 => true,
        _ => false,
    };
    let on_input = token0 == left;
    let mut b = Book {
        left,
        exact_in,
        token0,
        demand: n,
        input: 0,
        output: 0,
        protocol: 0,
        fund: 0,
        capped: false,
    };
    let mut path: Vec<_> = s
        .tick_arrays
        .iter()
        .enumerate()
        .flat_map(|(i, a)| {
            a.ticks
                .iter()
                .enumerate()
                .filter(move |(_, t)| open(t) && ((t.tick <= old) == left))
                .map(move |(j, t)| (i, j, t.tick))
        })
        .collect();
    if left {
        path.reverse();
    }
    if (left && p <= limit) || (!left && p >= limit) {
        return Err(err("RAYCLMM_PRICE_LIMIT"));
    }
    if let Some(d) = &mut s.dynamic_fee {
        begin(d, group, s.bank_unix_timestamp);
    }
    let mut fuel = s.max_steps;
    for (i, j, tick) in path {
        let price_at_tick = price(true, tick);
        let target = if left {
            price_at_tick.max(limit)
        } else {
            price_at_tick.min(limit)
        };
        loop {
            fuel = fuel
                .checked_sub(1)
                .ok_or_else(|| err("RAYCLMM_STEP_BUDGET"))?;
            let mut bound = target;
            let mut rate = s.trade_fee_rate;
            let mut grouped = false;
            if let Some(d) = &mut s.dynamic_fee {
                rate = ppm(d, group, s.tick_spacing, rate);
                b.capped |= rate == 100_000;
                grouped = l != 0 && d.volatility_accumulator != d.max_volatility_accumulator;
                if grouped {
                    let edge = ((group + i32::from(!left)) * spacing).clamp(-MAX, MAX);
                    let edge = price(true, edge);
                    bound = if left {
                        edge.max(target)
                    } else {
                        edge.min(target)
                    };
                }
            }
            let x = if p == bound {
                Step {
                    paid: 0,
                    out: 0,
                    price: p,
                    fee: 0,
                }
            } else {
                step(true, left, exact_in, on_input, rate, l, p, bound, b.demand)?
            };
            let prior = p;
            p = x.price;
            b.apply(s, x, l)?;
            if p == price_at_tick {
                let order = if let Some(o) = s.tick_arrays[i].ticks[j].limit_orders.as_mut() {
                    if b.demand > 0 && (o.orders_amount != 0 || o.part_filled_orders_remaining != 0)
                    {
                        Some(fill(o, b.demand, p, rate, left, exact_in, on_input)?)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(order) = order {
                    b.apply(s, order, l)?;
                }
                cross(s, i, j, left, &mut l)?;
            } else if p != prior {
                s.tick_current = tick_at(true, p);
            }
            if let Some(d) = &mut s.dynamic_fee {
                if !grouped {
                    let here = if p == price_at_tick {
                        tick
                    } else {
                        s.tick_current
                    };
                    group = here.div_euclid(spacing) - i32::from(!left && here % spacing == 0);
                    if d.volatility_accumulator < d.max_volatility_accumulator {
                        volatility(d, group);
                    }
                }
                group += sign;
            }
            if p == target || b.demand == 0 {
                break;
            }
        }
        if b.demand == 0 || p == limit {
            break;
        }
    }
    if capacity {
        return Ok(b);
    }
    if b.demand > 0 {
        return Err(if p == limit {
            err("RAYCLMM_PARTIAL_FILL")
        } else if fuel == 0 {
            err("RAYCLMM_STEP_BUDGET")
        } else {
            exhausted(s, left)
        });
    }
    if b.output == 0 {
        return Err(err("INSUFFICIENT_OUTPUT"));
    }
    s.sqrt_price_x64 = amount(p);
    s.liquidity = amount(l);
    update_clock(s, old);
    Ok(b)
}

fn simulate(
    pool: &Pool,
    n: &Amount,
    left: bool,
    exact_in: bool,
    external: bool,
) -> Result<(Swap, bool)> {
    if !exact_in && n.0.is_zero() {
        return Err(err("EXACT_OUT_ZERO_OUTPUT"));
    }
    // The manager validates the complete account graph before arithmetic.
    // Keep this structural gate in the oracle so malformed fixture cases
    // compare the same rejection code instead of entering the walk.
    pool.validate().map_err(|e| e)?;
    admission(pool, external)?;
    let n = u64::try_from(&n.0).map_err(|_| err("RAYCLMM_AMOUNT_WIDTH"))?;
    if n == 0 {
        return Err(err("ZERO_INPUT"));
    }
    let mut next_pool = pool.clone();
    let s = next_pool.raydium_clmm.as_mut().unwrap();
    position::update_rewards(s).map_err(err)?;
    let b = walk(s, left, exact_in, n, false)?;
    let capped = b.capped;
    let consumed_in = amount(b.input);
    let amount_out = amount(b.output);
    b.settle(s)?;
    Ok((
        Swap {
            consumed_in,
            amount_out,
            remaining_in: Amount::zero(),
            next_pool,
        },
        capped,
    ))
}

pub(super) fn quote(pool: &Pool, n: &Amount, left: bool, exact_in: bool) -> Result<Swap> {
    simulate(pool, n, left, exact_in, true).map(|(q, _)| q)
}

/// The step oracle is exercised with a separate stream for every direction,
/// exactness mode, and fee-token mode. Amounts are generated independently of
/// the cell index and every successful result compares all four returned
/// fields. This stays below the full-pool fixture cost while probing the
/// rounding and token-selected fee arithmetic directly.
#[test]
fn ray_step_random_independent_integer_cells() {
    let mut counts = [[[0usize; 2]; 2]; 2];
    let mut rng = Rng(0x7a91_02c4_33d1_8e77);
    for direction in 0..2 {
        for exactness in 0..2 {
            for fee_token in 0..2 {
                while counts[direction][exactness][fee_token] < 200 {
                    let tick = rng.range(0, 1_000) as i32 - 500;
                    let left = direction == 0;
                    let p = price(true, tick);
                    let jump = rng.range(1, 4) as i32;
                    let target_tick = if left { tick - jump } else { tick + jump };
                    let target = price(true, target_tick);
                    let liquidity = rng.range(1_000_000, 1_000_000_000_000);
                    let rate = rng.range(0, 100_000) as u32;
                    let remaining = rng.range(1, 1_000_000_000);
                    // The public exact-input helper represents the input-side
                    // branch. Exact-output exposes both token-fee branches.
                    let fee_on_input = exactness == 0 || fee_token == direction;
                    let expected = step(
                        true,
                        left,
                        exactness == 0,
                        fee_on_input,
                        rate,
                        liquidity as u128,
                        p,
                        target,
                        remaining,
                    );
                    let actual = if exactness == 0 {
                        xone_protocol_math::raydium_clmm::step_exact_in(
                            remaining,
                            rate,
                            liquidity as u128,
                            p,
                            target,
                            left,
                        )
                    } else {
                        xone_protocol_math::raydium_clmm::step_exact_out_with_fee(
                            remaining,
                            rate,
                            liquidity as u128,
                            p,
                            target,
                            left,
                            fee_on_input,
                        )
                    };
                    match (expected, actual) {
                        (Ok(a), Ok(b)) => {
                            assert_eq!(
                                a.paid,
                                b.amount_in + if fee_on_input { b.fee_amount } else { 0 }
                            );
                            assert_eq!(a.out, b.amount_out);
                            assert_eq!(a.fee, b.fee_amount);
                            assert_eq!(a.price, b.next_price);
                            counts[direction][exactness][fee_token] += 1;
                        }
                        (Err(a), Err(b)) => panic!("unexpected step rejection {a} / {b}"),
                        (Err(a), Ok(_)) => panic!("reference rejected {a}"),
                        (Ok(_), Err(b)) => panic!("production rejected {b}"),
                    }
                }
            }
        }
    }
    eprintln!("ray step cells={counts:?}");
    assert!(counts.iter().flatten().flatten().all(|n| *n >= 200));
}
