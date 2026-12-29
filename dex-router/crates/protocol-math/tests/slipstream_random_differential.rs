//! Independent Slipstream differential tests.
//!
//! The core tick walk is reused from `concentrated_random_differential/reference.rs`.
//! Slipstream fee splitting, reward accounting, tick outside flipping, raw balances,
//! dynamic fee views, and the observation ring are modeled below from the deployed
//! contract fixtures and the read-only runners in `integration/tools/reference` and
//! `integration/tools/ci/slipstream-extended-reference.cjs`.

#[path = "concentrated_random_differential/reference.rs"]
mod reference;

use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use reference::Path;
use std::collections::BTreeSet;
use xone_domain::{
    slipstream_context::{
        SlipstreamDynamicFee, SlipstreamModule, SlipstreamObservation, SlipstreamOrigin,
        SlipstreamState, SlipstreamTick,
    },
    v3::{sqrt_ratio_at_tick, V3BitmapWord, V3State, V3Tick, MAX_TICK, MIN_TICK},
    Amount, Pool, PoolData,
};
use xone_protocol_math::{slipstream_context, v3};

const VAULT: u64 = u64::MAX / 2;
const MILLION: u64 = 1_000_000;
const IMPLEMENTATION: &str = "0x254dffcd3277c0b1660f6d42efbb754edababc2b";
const FACTORY: &str = "0xc89ce4735882c9f0f0fe26686c53074e09b0d550";
const TOKEN0: &str = "0x5b1869d9a4c187f2eaa108f3062412ecf0526b24";
const TOKEN1: &str = "0xe78a0f7e598cc8b0bb87894b0f60dd2a88d6a8ab";
const VOTER: &str = "0x16613524e02ad97edfef371bc883f2f5d6c480a5";
const ORIGIN: &str = "0x90f8bf6a479f320ead074411a4b0e7944ea8c9c1";
const GAUGE: &str = "0x000000000000000000000000000000000000bead";
const REGISTRY: &str = "0x5c3f18f06cc09ca1910767a34a20f771039e37c0";
const IMPL_HASH: &str = "32b6a58cda63ff463603ed87921decc25b2be3345e39314005a5c818df3e984a";
const FACTORY_HASH: &str = "d81dd9fa73df4092c74e8db184a2d43c54313836717fa978ff963b2462f9e6c4";
const CODE_HASH: &str = "88b7d04ceabaafe81e91e0911b5e6e2ca3ae9812bc86d96d9c5dfef635503050";
const TOKEN_HASH: &str = "7e1a288e58505772829830d024e2441d14bfc835ada59c4876aa32be160e77dc";
const VOTER_HASH: &str = "621bb8e29a36ec7d8319e019a2ec47de06fee83e332465a893bd0b34955dff74";
const CTX_TEMPLATE: &str = "82642d5d25fe9bf09e9a7ef46673ca3922f4c47cbffddfc173ce4866aa65c2e4";
const FACTORY_TEMPLATE: &str = "0a403e2c20be57a38c85a3d298207b1b25d3ba849dcb36b43be50c7983bb7187";
const CUSTOM_SWAP_TEMPLATE: &str =
    "ddc9d6554ff8e4a364fb7965029dc7e7f000676c15650cbd336e6fe47209904c";
const CUSTOM_UNSTAKED_TEMPLATE: &str =
    "7f7aa9b5f067b30673550db0232bfec1c4c21344f1f1fa48bae97189e38fcae7";
const DYNAMIC_TEMPLATE: &str = "187b7edb56da74a9674a63daac04c68e4e2f5d5d497e6ee8a8695f4fcec3bcc6";
const ZERO: &str = "0x0000000000000000000000000000000000000000";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Protocol {
    V3,
    // Shared reference also serves the static Aerodrome Slipstream harness.
    Aerodrome,
    Orca,
    Ray,
}
impl Protocol {
    fn max_tick(self) -> i32 {
        match self {
            Self::V3 | Self::Aerodrome => 887272,
            Self::Orca | Self::Ray => 443636,
        }
    }

    fn is_v3(self) -> bool {
        matches!(self, Self::V3 | Self::Aerodrome)
    }
}
#[derive(Debug)]
struct Curve {
    protocol: Protocol,
    tick: i32,
    spacing: i32,
    price: BigUint,
    liquidity: u128,
    ticks: Vec<(i32, i128)>,
    fee: u32,
    fee_token0: Option<bool>,
}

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
    fn pick(self, n: u64) -> (Self, u64) {
        let (r, x) = self.next();
        (r, if n == 0 { 0 } else { x % n })
    }
}

fn mask(bits: usize) -> BigUint {
    (BigUint::one() << bits) - 1u8
}
fn wrap_add(a: &BigUint, b: &BigUint, bits: usize) -> BigUint {
    (a + b) & mask(bits)
}
fn wrap_sub(a: &BigUint, b: &BigUint, bits: usize) -> BigUint {
    ((a + (BigUint::one() << bits)) - b) & mask(bits)
}
fn ceil_div(a: &BigUint, b: &BigUint) -> BigUint {
    (a + b - 1u8) / b
}
fn wrap_signed(value: i128, bits: u32) -> i64 {
    let n = value & ((1i128 << bits) - 1);
    (if n & (1i128 << (bits - 1)) != 0 {
        n - (1i128 << bits)
    } else {
        n
    }) as i64
}
fn parse_net(value: &str) -> i128 {
    value.parse().unwrap()
}
fn amount(n: u64) -> Amount {
    Amount(BigUint::from(n))
}

fn transform_observation(
    o: &SlipstreamObservation,
    time: u32,
    tick: i32,
    liq: &Amount,
) -> SlipstreamObservation {
    let elapsed = time.wrapping_sub(o.block_timestamp);
    let cumulative = wrap_signed(
        o.tick_cumulative.parse::<i64>().unwrap() as i128 + i128::from(tick) * i128::from(elapsed),
        56,
    );
    let growth = (BigUint::from(elapsed) << 128usize) / liq.0.clone().max(BigUint::one());
    SlipstreamObservation {
        block_timestamp: time,
        tick_cumulative: cumulative.to_string(),
        seconds_per_liquidity_cumulative_x128: Amount(wrap_add(
            &o.seconds_per_liquidity_cumulative_x128.0,
            &growth,
            160,
        )),
        initialized: true,
    }
}

fn observe_ref(state: &SlipstreamState, ago: u32) -> Result<(i64, BigUint), String> {
    let time = state.timestamp as u32;
    let latest = state.observations[state.observation_index as usize].clone();
    let age = time.wrapping_sub(latest.block_timestamp);
    if ago <= age {
        let o = transform_observation(
            &latest,
            time.wrapping_sub(ago),
            state.core.tick,
            &state.core.liquidity,
        );
        return Ok((
            o.tick_cumulative.parse().unwrap(),
            o.seconds_per_liquidity_cumulative_x128.0,
        ));
    }
    let mut rows: Vec<_> = state.observations[..state.observation_cardinality as usize]
        .iter()
        .filter(|o| o.initialized)
        .collect();
    rows.sort_by_key(|o| std::cmp::Reverse(time.wrapping_sub(o.block_timestamp)));
    if rows.is_empty() || time.wrapping_sub(rows[0].block_timestamp) < ago {
        return Err("SLIPSTREAM_OBSERVATION_TOO_OLD".into());
    }
    for o in &rows {
        if time.wrapping_sub(o.block_timestamp) == ago {
            return Ok((
                o.tick_cumulative.parse().unwrap(),
                o.seconds_per_liquidity_cumulative_x128.0.clone(),
            ));
        }
    }
    for pair in rows.windows(2) {
        let older = time.wrapping_sub(pair[0].block_timestamp);
        let newer = time.wrapping_sub(pair[1].block_timestamp);
        if older > ago && ago > newer {
            let span = older - newer;
            let delta = older - ago;
            let a: i64 = pair[0].tick_cumulative.parse().unwrap();
            let b: i64 = pair[1].tick_cumulative.parse().unwrap();
            let cumulative = wrap_signed(
                i128::from(a)
                    + i128::from(wrap_signed(i128::from(b) - i128::from(a), 56))
                        * i128::from(delta)
                        / i128::from(span),
                56,
            );
            let dg = wrap_sub(
                &pair[1].seconds_per_liquidity_cumulative_x128.0,
                &pair[0].seconds_per_liquidity_cumulative_x128.0,
                160,
            );
            return Ok((
                cumulative,
                wrap_add(
                    &pair[0].seconds_per_liquidity_cumulative_x128.0,
                    &(dg * delta / span),
                    160,
                ),
            ));
        }
    }
    Err("SLIPSTREAM_OBSERVATION_TOO_OLD".into())
}

fn swap_fee_ref(state: &SlipstreamState, origin: &str) -> Result<u32, String> {
    let module = &state.swap_fee_module;
    let base = state.factory_default_fee;
    match module.kind.as_str() {
        "none" => Ok(base),
        "custom" => Ok(if module.custom_fee == 420 {
            0
        } else if module.custom_fee == 0 {
            base
        } else {
            module.custom_fee
        }),
        "dynamic" => {
            let d = module.dynamic.as_ref().unwrap();
            if d.base_fee == 420 {
                return Ok(0);
            }
            let base = if d.base_fee == 0 { base } else { d.base_fee };
            let o = state
                .origins
                .iter()
                .find(|x| x.origin == origin)
                .ok_or("SLIPSTREAM_ORIGIN_SCOPE_UNAVAILABLE")?;
            let latest = &state.observations[state.observation_index as usize];
            if d.initial_fee_enabled && latest.block_timestamp != state.timestamp as u32 {
                return Ok(if d.initial_fee == 0 {
                    base
                } else if d.initial_fee == 420 {
                    0
                } else {
                    d.initial_fee
                });
            }
            let (scale, cap) = if d.scaling_factor == 0 {
                (d.default_scaling_factor, d.default_fee_cap)
            } else {
                (d.scaling_factor, d.fee_cap)
            };
            let mut dynamic = BigUint::zero();
            if state.observation_cardinality >= d.seconds_ago / 2 {
                if let (Ok((past, _)), Ok((current, _))) =
                    (observe_ref(state, d.seconds_ago), observe_ref(state, 0))
                {
                    let difference = wrap_signed(i128::from(current) - i128::from(past), 56);
                    let average =
                        wrap_signed(i128::from(difference) / i128::from(d.seconds_ago), 24);
                    let delta = wrap_signed(i128::from(state.core.tick) - i128::from(average), 24);
                    dynamic = BigUint::from(delta.unsigned_abs()) * scale / MILLION;
                }
            }
            let fee = (BigUint::from(base) + dynamic).min(BigUint::from(cap));
            let discount = (fee.clone() * BigUint::from(o.discount) + BigUint::from(MILLION - 1))
                / BigUint::from(MILLION);
            Ok((fee - discount).to_u32().unwrap())
        }
        _ => Err("SLIPSTREAM_UNKNOWN_MODULE".into()),
    }
}
fn unstaked_fee_ref(state: &SlipstreamState) -> Result<u32, String> {
    if !state.voter_gauge_alive || state.voter_gauge == ZERO {
        return Ok(0);
    }
    match state.unstaked_fee_module.kind.as_str() {
        "none" => Ok(state.factory_default_unstaked_fee),
        "custom" => Ok(if state.unstaked_fee_module.custom_fee == 420 {
            0
        } else if state.unstaked_fee_module.custom_fee == 0 {
            100_000
        } else {
            state.unstaked_fee_module.custom_fee
        }),
        _ => Err("SLIPSTREAM_UNSTAKED_MODULE_KIND".into()),
    }
}
fn adjust_liq(value: &BigUint, net: i128, zero: bool) -> Result<BigUint, String> {
    let magnitude = BigUint::from(net.unsigned_abs());
    let subtract = (net < 0) ^ zero;
    let out = if subtract {
        if value < &magnitude {
            return Err("SLIPSTREAM_STAKED_LIQUIDITY_RANGE".into());
        }
        value - magnitude
    } else {
        value + magnitude
    };
    if out.bits() > 128 {
        return Err("SLIPSTREAM_STAKED_LIQUIDITY_RANGE".into());
    }
    Ok(out)
}

fn settle_reference(
    parent: &Pool,
    before: &SlipstreamState,
    input: &Amount,
    zero: bool,
    q: xone_protocol_math::Swap,
    traces: Vec<v3::V3StepTrace>,
) -> Result<(SlipstreamState, Amount), String> {
    if (if zero {
        &before.raw_balance1.0
    } else {
        &before.raw_balance0.0
    }) < &q.amount_out.0
    {
        return Err("SLIPSTREAM_RAW_BALANCE".into());
    }
    let next_core = q
        .next_pool
        .v3
        .as_ref()
        .ok_or("SLIPSTREAM_CORE_REQUIRED")?
        .clone();
    let mut next = before.clone();
    let mut staked = before.staked_liquidity.0.clone();
    let mut global = if zero {
        before.fee_growth_global0.0.clone()
    } else {
        before.fee_growth_global1.0.clone()
    };
    let mut gauge = BigUint::zero();
    let mut reward_updated = false;
    let latest = transform_observation(
        &before.observations[before.observation_index as usize],
        before.timestamp as u32,
        before.core.tick,
        &before.core.liquidity,
    );
    for step in traces {
        if !step.liquidity.is_zero() {
            if staked > step.liquidity {
                return Err("SLIPSTREAM_STAKED_LIQUIDITY_RANGE".into());
            }
            let (lp, gf) = if staked == step.liquidity {
                (BigUint::zero(), step.fee_amount.clone())
            } else {
                let base = ceil_div(&(&step.fee_amount * &staked), &step.liquidity);
                let unstaked = &step.fee_amount - &base;
                let extra = ceil_div(
                    &(&unstaked * BigUint::from(unstaked_fee_ref(before)?)),
                    &BigUint::from(MILLION),
                );
                (&unstaked - &extra, base + extra)
            };
            if staked != step.liquidity {
                let growth = (&lp << 128usize) / (&step.liquidity - &staked);
                if growth.bits() > 256 {
                    return Err("SLIPSTREAM_FEE_GROWTH_OVERFLOW".into());
                }
                global = wrap_add(&global, &growth, 256);
            }
            gauge = wrap_add(&gauge, &gf, 128);
        }
        if let Some(tick) = step.crossed_tick {
            if !reward_updated {
                let delta =
                    BigUint::from(before.timestamp as u32) - BigUint::from(before.last_updated);
                let reward = ((&before.reward_rate.0 * delta) & mask(256))
                    .min(before.reward_reserve.0.clone());
                next.reward_reserve = Amount(&before.reward_reserve.0 - &reward);
                if before.staked_liquidity.0.is_zero() {
                    next.rollover = Amount(wrap_add(&before.rollover.0, &reward, 256));
                } else {
                    next.reward_growth_global = Amount(wrap_add(
                        &before.reward_growth_global.0,
                        &((&reward << 128usize) / &before.staked_liquidity.0),
                        256,
                    ));
                }
                next.last_updated = before.timestamp as u32;
                reward_updated = true;
            }
            let i = next
                .ticks
                .binary_search_by_key(&tick, |t| t.tick)
                .map_err(|_| "SLIPSTREAM_FULL_TICK_SET")?;
            let info = &mut next.ticks[i];
            let fg0 = if zero {
                global.clone()
            } else {
                before.fee_growth_global0.0.clone()
            };
            let fg1 = if zero {
                before.fee_growth_global1.0.clone()
            } else {
                global.clone()
            };
            info.fee_growth_outside0 = Amount(wrap_sub(&fg0, &info.fee_growth_outside0.0, 256));
            info.fee_growth_outside1 = Amount(wrap_sub(&fg1, &info.fee_growth_outside1.0, 256));
            info.reward_growth_outside = Amount(wrap_sub(
                &next.reward_growth_global.0,
                &info.reward_growth_outside.0,
                256,
            ));
            info.tick_cumulative_outside = wrap_signed(
                latest.tick_cumulative.parse::<i64>().unwrap() as i128
                    - info.tick_cumulative_outside.parse::<i64>().unwrap() as i128,
                56,
            )
            .to_string();
            info.seconds_per_liquidity_outside_x128 = Amount(wrap_sub(
                &latest.seconds_per_liquidity_cumulative_x128.0,
                &info.seconds_per_liquidity_outside_x128.0,
                160,
            ));
            info.seconds_outside = (before.timestamp as u32).wrapping_sub(info.seconds_outside);
            staked = adjust_liq(&staked, parse_net(&info.staked_liquidity_net), zero)?;
            let liquidity = adjust_liq(&step.liquidity, parse_net(&info.liquidity_net), zero)?;
            if staked > liquidity {
                return Err("SLIPSTREAM_STAKED_LIQUIDITY_RANGE".into());
            }
        }
    }
    if next_core.tick != before.core.tick {
        let last = &before.observations[before.observation_index as usize];
        if last.block_timestamp != before.timestamp as u32 {
            let cardinality = if before.observation_cardinality_next
                > before.observation_cardinality
                && before.observation_index == before.observation_cardinality - 1
            {
                before.observation_cardinality_next
            } else {
                before.observation_cardinality
            };
            let index = (before.observation_index + 1) % cardinality;
            let o = transform_observation(
                last,
                before.timestamp as u32,
                before.core.tick,
                &before.core.liquidity,
            );
            let rows = std::sync::Arc::make_mut(&mut next.observations);
            rows[index as usize] = o;
            next.observation_index = index;
            next.observation_cardinality = cardinality;
        }
    }
    next.core = next_core;
    next.staked_liquidity = Amount::checked(staked).map_err(|e| e.0)?;
    if zero {
        next.fee_growth_global0 = Amount(global);
        next.gauge_fees0 = Amount(wrap_add(&before.gauge_fees0.0, &gauge, 128));
        next.raw_balance0 = Amount::checked(&before.raw_balance0.0 + &input.0).map_err(|e| e.0)?;
        next.raw_balance1 =
            Amount::checked(&before.raw_balance1.0 - &q.amount_out.0).map_err(|e| e.0)?;
    } else {
        next.fee_growth_global1 = Amount(global);
        next.gauge_fees1 = Amount(wrap_add(&before.gauge_fees1.0, &gauge, 128));
        next.raw_balance1 = Amount::checked(&before.raw_balance1.0 + &input.0).map_err(|e| e.0)?;
        next.raw_balance0 =
            Amount::checked(&before.raw_balance0.0 - &q.amount_out.0).map_err(|e| e.0)?;
    }
    let unstaked = unstaked_fee_ref(&next)?;
    let view_fees: Vec<u32> = next
        .origins
        .iter()
        .map(|o| swap_fee_ref(&next, &o.origin))
        .collect::<Result<Vec<_>, _>>()?;
    for (o, fee) in next.origins.iter_mut().zip(view_fees) {
        o.view_swap_fee = fee;
        o.view_unstaked_fee = unstaked;
    }
    next.view_swap_fee = swap_fee_ref(&next, &next.view_origin)?;
    next.view_unstaked_fee = unstaked;
    next.derived = true;
    next.validate_pool(parent).map_err(|e| e.0)?;
    Ok((next, q.amount_out))
}

fn thin_pool(parent: &Pool, state: &SlipstreamState, fee: u32) -> Pool {
    let mut p = parent.clone();
    p.slipstream_context = None;
    p.v3 = Some(state.core.clone());
    p.protocol = "uniswap-v3".into();
    p.adapter_version = "uniswap-v3/core-1".into();
    p.fee_numerator = u64::from(fee);
    p.fee_denominator = MILLION;
    p
}
fn reference_quote(
    parent: &Pool,
    input: &Amount,
    zero: bool,
    exact_out: bool,
    origin: &str,
) -> Result<xone_protocol_math::Swap, String> {
    let state = parent.slipstream_context.as_ref().unwrap();
    let fee = swap_fee_ref(state, origin)?;
    let thin = thin_pool(parent, state, fee);
    let (q, traces) = if exact_out {
        v3::quote_exact_out_with_trace(&thin, input, zero).map_err(|e| e.0)?
    } else {
        v3::quote_exact_in_with_trace(&thin, input, zero).map_err(|e| e.0)?
    };
    let in_amount = q.consumed_in.clone();
    let (next, output) = settle_reference(parent, state, &in_amount, zero, q, traces)?;
    let mut pool = parent.clone();
    pool.slipstream_context = Some(next);
    Ok(xone_protocol_math::Swap {
        amount_out: output,
        consumed_in: in_amount,
        remaining_in: Amount::zero(),
        next_pool: pool,
    })
}

fn module_none() -> SlipstreamModule {
    SlipstreamModule {
        kind: "none".into(),
        address: ZERO.into(),
        code_sha256: String::new(),
        template_sha256: String::new(),
        factory: ZERO.into(),
        custom_fee: 0,
        dynamic: None,
    }
}
fn module_custom(address: &str, fee: u32, template: &str) -> SlipstreamModule {
    SlipstreamModule {
        kind: "custom".into(),
        address: address.into(),
        code_sha256: CODE_HASH.into(),
        template_sha256: template.into(),
        factory: FACTORY.into(),
        custom_fee: fee,
        dynamic: None,
    }
}

fn field_seed(seed: u64, tick: i32, salt: u64) -> u64 {
    let mut x = seed ^ (tick as i64 as u64).wrapping_mul(0x9e3779b97f4a7c15) ^ salt;
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58476d1ce4e5b9);
    x ^= x >> 27;
    x
}

fn wide_field(seed: u64, tick: i32, salt: u64, bits: usize) -> BigUint {
    let x = field_seed(seed, tick, salt);
    let y = field_seed(seed, tick, salt.wrapping_add(1));
    let z = field_seed(seed, tick, salt.wrapping_add(2));
    let mut out = (BigUint::from(x) << 128usize) | (BigUint::from(y) << 64usize) | BigUint::from(z);
    out &= mask(bits);
    if seed.wrapping_add(salt) % 7 == 0 {
        out |= mask(bits) ^ (BigUint::one() << (bits - 1));
    }
    out
}

fn signed_field(seed: u64, tick: i32, salt: u64) -> i64 {
    wrap_signed(field_seed(seed, tick, salt) as i128, 56)
}

fn random_pool(seed: u64, stake_mode: u8, force_none: bool) -> Pool {
    let mut rng = Rng(seed);
    let (r, spacing_i) = rng.pick(6);
    rng = r;
    let spacing = [1, 10, 50, 100, 200, 2000][spacing_i as usize];
    let (r, raw) = rng.pick((887_000i64 * 2 + 1) as u64);
    rng = r;
    let mut center = (raw as i32 - 887_000).div_euclid(spacing) * spacing;
    let margin = spacing * 40;
    center = center.clamp(MIN_TICK + margin, MAX_TICK - margin);
    center = center.div_euclid(spacing) * spacing;
    let (r, nrange) = rng.pick(7);
    rng = r;
    let nrange = 3 + nrange as i32;
    let current = center
        + if spacing == 1 {
            0
        } else {
            rng.pick(spacing as u64).1 as i32
        };
    let mut rows: Vec<(i32, u128, i128, i128)> = Vec::new();
    for j in -nrange..=nrange {
        let low = center + 2 * j * spacing;
        let high = low + spacing;
        let (r, raw_l) = rng.pick(1_000_000_000_000_000);
        rng = r;
        let l = 1_000_000_000u128 + raw_l as u128;
        let stake = match stake_mode {
            0 => 0,
            2 => l,
            _ => 1 + (rng.pick(l as u64).1 as u128 % l),
        };
        rows.push((low, l, l as i128, stake as i128));
        rows.push((high, l, -(l as i128), -(stake as i128)));
    }
    rows.sort_by_key(|x| x.0);
    let mut ticks = Vec::new();
    let mut cursor = 0;
    while cursor < rows.len() {
        let tick = rows[cursor].0;
        let mut gross = 0u128;
        let mut net = 0i128;
        let mut staked_net = 0i128;
        for row in rows.iter().filter(|x| x.0 == tick) {
            gross = gross.saturating_add(row.1);
            net += row.2;
            staked_net += row.3;
        }
        ticks.push((tick, gross, net, staked_net));
        while cursor < rows.len() && rows[cursor].0 == tick {
            cursor += 1;
        }
    }
    let active: u128 = rows
        .iter()
        .filter(|(t, _, _, _)| *t <= current)
        .map(|x| x.2)
        .sum::<i128>()
        .max(0) as u128;
    let active = active.min(u128::MAX / 4);
    let staked_active: u128 = rows
        .iter()
        .filter(|(t, _, _, _)| *t <= current)
        .map(|x| x.3)
        .sum::<i128>()
        .max(0) as u128;
    let staked_active = staked_active.min(active);
    let price_lo = sqrt_ratio_at_tick(current).unwrap();
    let price_hi = sqrt_ratio_at_tick(current + 1).unwrap();
    let (r, frac) = rng.pick(1_000_001);
    rng = r;
    let price = &price_lo + (&price_hi - &price_lo) * frac / 1_000_000u64;
    let mut words = Vec::new();
    let compressed: Vec<i32> = ticks.iter().map(|x| x.0.div_euclid(spacing)).collect();
    let min_word = compressed.iter().min().unwrap().div_euclid(256);
    let max_word = compressed.iter().max().unwrap().div_euclid(256);
    for word_pos in min_word..=max_word {
        let mut bitmap = BigUint::zero();
        for c in &compressed {
            if c.div_euclid(256) == word_pos {
                bitmap |= BigUint::one() << c.rem_euclid(256) as usize;
            }
        }
        words.push(V3BitmapWord {
            word_pos,
            bitmap: Amount(bitmap),
        });
    }
    let v3_ticks: Vec<V3Tick> = ticks
        .iter()
        .map(|(tick, gross, net, _)| V3Tick {
            tick: *tick,
            liquidity_gross: Amount(BigUint::from(*gross)),
            liquidity_net: net.to_string(),
        })
        .collect();
    let core = V3State {
        implementation: IMPLEMENTATION.into(),
        implementation_code_sha256: IMPL_HASH.into(),
        factory_code_sha256: FACTORY_HASH.into(),
        fee_protocol: 0,
        sqrt_price_x96: Amount(price),
        tick: current,
        liquidity: Amount(BigUint::from(active)),
        tick_spacing: spacing,
        factory: FACTORY.into(),
        code_sha256: CODE_HASH.into(),
        max_steps: 512,
        tick_words: words,
        ticks: v3_ticks,
        swap_fees: None,
        oracle: None,
    };
    let max_ticks = MAX_TICK / spacing - MIN_TICK / spacing + 1;
    let max_liquidity = ((BigUint::one() << 128usize) - 1u8) / BigUint::from(max_ticks as u32);
    let (r, now_delta) = rng.pick(10_000);
    rng = r;
    let timestamp = 1_794_009_600u64 + now_delta;
    let (card_next, card, forced_index) = match seed % 4 {
        0 => (8u32, 4u32, Some(1u32)),
        1 => (8u32, 4u32, Some(3u32)),
        2 => (1u32, 1u32, Some(0u32)),
        _ => {
            let (r, next) = rng.pick(20);
            rng = r;
            let next = next as u32 + 1;
            let (r, current) = rng.pick(next as u64);
            rng = r;
            (next, current as u32 + 1, None)
        }
    };
    let full = card == card_next;
    let index = forced_index.unwrap_or_else(|| rng.pick(card as u64).1 as u32);
    let mut observations = vec![
        SlipstreamObservation {
            block_timestamp: 1,
            tick_cumulative: "0".into(),
            seconds_per_liquidity_cumulative_x128: Amount::zero(),
            initialized: false
        };
        card_next as usize
    ];
    let count = if full { card } else { index + 1 };
    let start = if full { (index + 1) % card } else { 0 };
    for pos in 0..count {
        let slot = (start + pos) % card;
        let age = count - 1 - pos + u32::from(seed % 4 == 0);
        observations[slot as usize] = SlipstreamObservation {
            block_timestamp: (timestamp as u32).wrapping_sub(age * 2),
            tick_cumulative: ((current as i64) * (timestamp as i64 % 10_000) + pos as i64)
                .to_string(),
            seconds_per_liquidity_cumulative_x128: Amount(BigUint::from(pos as u64 + 1) << 80usize),
            initialized: true,
        };
    }
    let module_choice = seed % 3;
    let swap_module = if force_none || module_choice == 0 {
        module_none()
    } else if module_choice == 1 {
        module_custom(
            "0x000000000000000000000000000000000000cafe",
            if seed % 5 == 0 {
                0
            } else if seed % 7 == 0 {
                30_000
            } else {
                rng.pick(30_001).1 as u32
            },
            CUSTOM_SWAP_TEMPLATE,
        )
    } else {
        module_custom(
            "0x000000000000000000000000000000000000cafe",
            1,
            DYNAMIC_TEMPLATE,
        )
    };
    let swap_module = if swap_module.template_sha256 == DYNAMIC_TEMPLATE {
        SlipstreamModule {
            kind: "dynamic".into(),
            address: swap_module.address,
            code_sha256: CODE_HASH.into(),
            template_sha256: DYNAMIC_TEMPLATE.into(),
            factory: FACTORY.into(),
            custom_fee: 0,
            dynamic: Some(SlipstreamDynamicFee {
                base_fee: if seed % 11 == 0 {
                    0
                } else if seed % 13 == 0 {
                    420
                } else {
                    rng.pick(30_001).1 as u32
                },
                fee_cap: if seed % 17 == 0 {
                    50_000
                } else {
                    1 + rng.pick(50_000).1 as u32
                },
                scaling_factor: if seed % 19 == 0 {
                    0
                } else if seed % 23 == 0 {
                    1_000_000_000_000_000_000
                } else {
                    rng.pick(1_000_000_000_000_000_001).1
                },
                initial_fee_enabled: rng.pick(2).1 == 1,
                initial_fee: if seed % 29 == 0 {
                    0
                } else if seed % 31 == 0 {
                    420
                } else {
                    rng.pick(50_001).1 as u32
                },
                default_scaling_factor: if seed % 37 == 0 {
                    1_000_000_000_000_000_000
                } else {
                    1 + rng.pick(1_000_000_000_000_000_000).1
                },
                default_fee_cap: if seed % 41 == 0 {
                    50_000
                } else {
                    1 + rng.pick(50_000).1 as u32
                },
                seconds_ago: if seed % 33 == 2 { 131_069 } else { 3 },
            }),
        }
    } else {
        swap_module
    };
    let unstaked_module = if rng.pick(2).1 == 0 {
        module_none()
    } else {
        module_custom(
            "0x000000000000000000000000000000000000d00d",
            if seed % 53 == 0 {
                0
            } else if seed % 59 == 0 {
                420
            } else if seed % 61 == 0 {
                500_000
            } else {
                rng.pick(500_001).1 as u32
            },
            CUSTOM_UNSTAKED_TEMPLATE,
        )
    };
    let gauge_alive = rng.pick(2).1 == 1;
    let gauge = if rng.pick(4).1 == 0 {
        ZERO.into()
    } else {
        GAUGE.into()
    };
    let mut origins = vec![SlipstreamOrigin {
        origin: ORIGIN.into(),
        discount: if swap_module.kind == "dynamic" {
            match (seed / 3) % 3 {
                0 => 0,
                1 => 500_000,
                _ => rng.pick(500_001).1 as u32,
            }
        } else {
            0
        },
        view_swap_fee: 0,
        view_unstaked_fee: 0,
    }];
    let mut state = SlipstreamState {
        core,
        implementation_template_sha256: CTX_TEMPLATE.into(),
        factory_template_sha256: FACTORY_TEMPLATE.into(),
        token0_code_sha256: TOKEN_HASH.into(),
        token1_code_sha256: TOKEN_HASH.into(),
        factory_voter: VOTER.into(),
        voter_code_sha256: VOTER_HASH.into(),
        voter_gauge: gauge,
        voter_gauge_alive: gauge_alive,
        factory_default_fee: if seed % 67 == 0 {
            1
        } else if seed % 71 == 0 {
            100_000
        } else {
            1 + rng.pick(100_000).1 as u32
        },
        factory_default_unstaked_fee: if seed % 73 == 0 {
            0
        } else if seed % 79 == 0 {
            500_000
        } else {
            rng.pick(500_001).1 as u32
        },
        factory_registered: true,
        swap_fee_module: swap_module,
        unstaked_fee_module: unstaked_module,
        origins: origins.clone(),
        view_origin: ORIGIN.into(),
        view_swap_fee: 0,
        view_unstaked_fee: 0,
        raw_balance0: Amount((BigUint::one() << 240usize) + wide_field(seed, 0, 901, 64)),
        raw_balance1: Amount((BigUint::one() << 240usize) + wide_field(seed, 1, 902, 64)),
        fee_growth_global0: Amount(wide_field(seed, 0, 903, 256)),
        fee_growth_global1: Amount(wide_field(seed, 1, 904, 256)),
        reward_growth_global: Amount(wide_field(seed, 2, 905, 256)),
        gauge_fees0: Amount(wide_field(seed, 0, 906, 128)),
        gauge_fees1: Amount(wide_field(seed, 1, 907, 128)),
        reward_rate: amount(if seed % 2 == 0 {
            10_000 + rng.pick(10_000).1
        } else {
            1 + rng.pick(1_000).1
        }),
        reward_reserve: amount(if seed % 2 == 0 {
            1_000 + rng.pick(10_000).1
        } else {
            10_000_000 + rng.pick(10_000_000).1
        }),
        period_finish: amount(match seed % 3 {
            0 => timestamp.saturating_sub(100),
            1 => timestamp,
            _ => timestamp + rng.pick(10_000).1,
        }),
        rollover: amount(rng.pick(1_000_000).1),
        staked_liquidity: Amount(BigUint::from(staked_active)),
        last_updated: (timestamp as u32).wrapping_sub(rng.pick(100).1 as u32),
        max_liquidity_per_tick: Amount(max_liquidity),
        gauge: GAUGE.into(),
        nft: ZERO.into(),
        factory_registry: REGISTRY.into(),
        observation_index: index,
        observation_cardinality: card,
        observation_cardinality_next: card_next,
        unlocked: true,
        ticks: ticks
            .iter()
            .map(|(tick, gross, net, staked_net)| SlipstreamTick {
                tick: *tick,
                liquidity_gross: Amount(BigUint::from(*gross)),
                liquidity_net: net.to_string(),
                staked_liquidity_net: staked_net.to_string(),
                fee_growth_outside0: Amount(wide_field(seed, *tick, 11, 256)),
                fee_growth_outside1: Amount(wide_field(seed, *tick, 12, 256)),
                reward_growth_outside: Amount(wide_field(seed, *tick, 13, 256)),
                tick_cumulative_outside: signed_field(seed, *tick, 14).to_string(),
                seconds_per_liquidity_outside_x128: Amount(wide_field(seed, *tick, 15, 160)),
                seconds_outside: field_seed(seed, *tick, 16) as u32,
                initialized: true,
            })
            .collect(),
        observations: std::sync::Arc::from(observations),
        block_hash: format!("0x{:064x}", seed),
        block_number: seed,
        timestamp,
        max_observations: 20,
        derived: false,
    };
    let fee = swap_fee_ref(&state, ORIGIN).unwrap();
    let unstaked = unstaked_fee_ref(&state).unwrap();
    origins[0].view_swap_fee = fee;
    origins[0].view_unstaked_fee = unstaked;
    state.origins = origins;
    state.view_swap_fee = fee;
    state.view_unstaked_fee = unstaked;
    let pool = PoolData {
        trident_constant_product: None,
        pancake_lm: None,
        pancake_bsc_lm: None,
        slipstream_context: Some(state),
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
        singleton_cl: None,
        stable: None,
        v2: None,
        v3: None,
        chain_key: "evm:31337".into(),
        pool_id: format!("0x{:040x}", seed),
        protocol: "aerodrome-slipstream-context".into(),
        token0: TOKEN0.into(),
        token1: TOKEN1.into(),
        reserve0: Amount::zero(),
        reserve1: Amount::zero(),
        fee_numerator: 0,
        fee_denominator: MILLION,
        adapter_version: "aerodrome-slipstream/f8717faa-module-1".into(),
        token_behavior: "standard".into(),
    };
    let pool: Pool = pool.into();
    pool.validate().unwrap_or_else(|e| {
        panic!(
            "random state invalid seed={seed}: {} ticks={:?} words={:?} spacing={} current={}",
            e.0,
            pool.slipstream_context
                .as_ref()
                .unwrap()
                .core
                .ticks
                .iter()
                .map(|t| t.tick)
                .collect::<Vec<_>>(),
            pool.slipstream_context
                .as_ref()
                .unwrap()
                .core
                .tick_words
                .iter()
                .map(|w| (w.word_pos, w.bitmap.0.clone()))
                .collect::<Vec<_>>(),
            spacing,
            current
        )
    });
    pool
}

fn curve_for(pool: &Pool) -> Curve {
    let s = pool.slipstream_context.as_ref().unwrap();
    Curve {
        protocol: Protocol::V3,
        tick: s.core.tick,
        spacing: s.core.tick_spacing,
        price: s.core.sqrt_price_x96.0.clone(),
        liquidity: s.core.liquidity.0.to_u128().unwrap(),
        ticks: s
            .core
            .ticks
            .iter()
            .map(|t| (t.tick, t.liquidity_net.parse().unwrap()))
            .collect(),
        fee: s.view_swap_fee,
        fee_token0: None,
    }
}

fn refresh_views(pool: &mut Pool) {
    let state = pool.slipstream_context.as_mut().unwrap();
    let fee = swap_fee_ref(state, &state.view_origin).unwrap();
    let unstaked = unstaked_fee_ref(state).unwrap();
    state.view_swap_fee = fee;
    state.view_unstaked_fee = unstaked;
    let origins = state.origins.clone();
    let origin_fees: Vec<u32> = origins
        .iter()
        .map(|origin| swap_fee_ref(state, &origin.origin).unwrap())
        .collect();
    for (slot, fee) in origin_fees.into_iter().enumerate() {
        state.origins[slot].view_swap_fee = fee;
        state.origins[slot].view_unstaked_fee = unstaked;
    }
}

fn observation_requires_interpolation(state: &SlipstreamState, ago: u32) -> bool {
    let now = state.timestamp as u32;
    let mut ages: Vec<u32> = state.observations[..state.observation_cardinality as usize]
        .iter()
        .filter(|o| o.initialized)
        .map(|o| now.wrapping_sub(o.block_timestamp))
        .collect();
    ages.sort_unstable();
    ages.windows(2).any(|pair| pair[0] < ago && ago < pair[1])
}

fn amount_for(pool: &Pool, zero: bool, i: usize, exact_out: bool) -> Amount {
    let c = curve_for(pool);
    let edges = Path::new(&c, zero).boundaries();
    let positive: Vec<_> = edges
        .into_iter()
        .filter(|(a, b)| {
            if exact_out {
                !b.is_zero()
            } else {
                !a.is_zero()
            }
        })
        .collect();
    if positive.is_empty() {
        return Amount(BigUint::one());
    }
    let (a, b) = positive[i % positive.len()].clone();
    let n = if exact_out { b } else { a };
    Amount(n.max(BigUint::one()))
}
fn amount_for_variant(pool: &Pool, zero: bool, i: usize, variant: usize) -> Amount {
    let c = curve_for(pool);
    let edges = Path::new(&c, zero).boundaries();
    let positive: Vec<_> = edges.into_iter().filter(|(_, b)| !b.is_zero()).collect();
    if positive.is_empty() {
        return Amount(BigUint::one());
    }
    let base = if variant == 0 {
        positive[i % positive.len()].1.clone()
    } else if variant == 3 {
        positive.last().unwrap().1.clone()
    } else {
        positive[i % positive.len()].1.clone()
    };
    let value = match variant {
        1 if base > BigUint::one() => base - 1u8,
        2 => base + 1u8,
        _ => base,
    };
    Amount(value.max(BigUint::one()))
}
fn exact_in_variant(pool: &Pool, zero: bool, i: usize, variant: usize) -> Amount {
    let c = curve_for(pool);
    let positive: Vec<_> = Path::new(&c, zero)
        .boundaries()
        .into_iter()
        .filter(|(a, _)| !a.is_zero())
        .collect();
    if positive.is_empty() {
        return Amount(BigUint::one());
    }
    let boundary = positive[i % positive.len()].0.clone();
    let log_budget = BigUint::one() << ((i.wrapping_mul(37) % 96) + 1);
    let base = if variant == 0 {
        boundary.min(log_budget)
    } else {
        boundary
    };
    let value = match variant {
        1 if base > BigUint::one() => base - 1u8,
        2 => base + 1u8,
        _ => base,
    };
    Amount(value.max(BigUint::one()))
}
fn crossed_two_ticks(pool: &Pool, zero: bool, input: &Amount, exact_out: bool) -> bool {
    let c = curve_for(pool);
    let edges = Path::new(&c, zero).boundaries();
    let mut crossed = 0usize;
    for (a, b) in edges {
        let boundary = if exact_out { b } else { a };
        if !boundary.is_zero() && boundary <= input.0 {
            crossed += 1;
        }
    }
    crossed >= 2
}

fn crossed_empty_gap(pool: &Pool, zero: bool, input: &Amount) -> bool {
    let c = curve_for(pool);
    let boundaries = Path::new(&c, zero).boundaries();
    boundaries
        .iter()
        .filter(|(a, _)| !a.is_zero() && *a <= input.0)
        .count()
        >= 3
}
fn assert_quote(pool: &Pool, input: &Amount, zero: bool, exact_out: bool, label: &str) -> bool {
    let origin = &pool.slipstream_context.as_ref().unwrap().view_origin;
    let expected = reference_quote(pool, input, zero, exact_out, origin);
    let actual = if exact_out {
        slipstream_context::quote_exact_out(pool, input, zero, origin)
    } else {
        slipstream_context::quote_exact_in(pool, input, zero, origin)
    };
    match (expected, actual) {
        (Ok(e), Ok(a)) => {
            assert_eq!(a.amount_out, e.amount_out, "{label} output");
            assert_eq!(a.consumed_in, e.consumed_in, "{label} consumed");
            assert_eq!(a.remaining_in, e.remaining_in, "{label} remaining");
            assert_eq!(
                serde_json::to_value(&a.next_pool).unwrap(),
                serde_json::to_value(&e.next_pool).unwrap(),
                "{label} complete next_pool"
            );
            true
        }
        (Err(e), Err(a)) => {
            assert_eq!(a.0, e, "{label} error code");
            false
        }
        (Ok(_), Err(a)) => panic!("{label} reference succeeded, production failed {}", a.0),
        (Err(e), Ok(_)) => panic!("{label} reference failed {e}, production succeeded"),
    }
}

#[test]
fn real_contract_fixtures_reference_first_full_state() {
    let value: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/slipstream-context-state.json"
    ))
    .unwrap();
    let mut full = 0;
    for case in value["cases"].as_array().unwrap() {
        if case["full_consumption"] == true {
            let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
            let input: Amount = case["input"].as_str().unwrap().parse().unwrap();
            let zero = case["zero_for_one"].as_bool().unwrap();
            let origin = pool
                .slipstream_context
                .as_ref()
                .unwrap()
                .view_origin
                .clone();
            let expected = reference_quote(&pool, &input, zero, false, &origin)
                .unwrap_or_else(|e| panic!("fixture reference {}: {e}", case["index"]));
            assert_eq!(
                serde_json::to_value(expected.next_pool).unwrap(),
                case["expected_pool"],
                "fixture reference full state {}",
                case["index"]
            );
            full += 1;
        }
    }
    assert_eq!(full, 90);
}

#[test]
fn slipstream_random_differential_exact_in_and_out_all_fields() {
    let mut counts = [[0usize; 2]; 2];
    let mut crossed = [[0usize; 2]; 2];
    let mut out_variants = [[0usize; 4]; 2];
    let mut in_variants = [[0usize; 3]; 2];
    let mut empty_gap = [[0usize; 2]; 3];
    let mut expansion = [[0usize; 2]; 3];
    let mut expansion_end = [[0usize; 2]; 3];
    let mut cardinality_one = [0usize; 2];
    for mode in 0..3u8 {
        for i in 0..180usize {
            for zero in [true, false] {
                let pool = random_pool(0x5100_0000 + mode as u64 * 10_000 + i as u64, mode, false);
                let input_variant = i % 3;
                let input = exact_in_variant(&pool, zero, i + mode as usize, input_variant);
                let exact_in_ok = assert_quote(
                    &pool,
                    &input,
                    zero,
                    false,
                    &format!("exact-in mode={mode} zero={zero} i={i}"),
                );
                let produced = slipstream_context::quote_exact_in(
                    &pool,
                    &input,
                    zero,
                    &pool.slipstream_context.as_ref().unwrap().view_origin,
                );
                match produced {
                    Ok(produced) => {
                        let next_state = produced.next_pool.slipstream_context.as_ref().unwrap();
                        if exact_in_ok
                            && !next_state.core.liquidity.0.is_zero()
                            && crossed_empty_gap(&pool, zero, &input)
                        {
                            empty_gap[mode as usize][usize::from(zero)] += 1;
                        }
                        let before_state = pool.slipstream_context.as_ref().unwrap();
                        if exact_in_ok && crossed_two_ticks(&pool, zero, &input, false) {
                            if before_state.observation_cardinality == 1 {
                                cardinality_one[usize::from(zero)] += 1;
                            } else if before_state.observation_cardinality_next
                                > before_state.observation_cardinality
                            {
                                if before_state.observation_index
                                    == before_state.observation_cardinality - 1
                                {
                                    expansion_end[mode as usize][usize::from(zero)] += 1;
                                } else {
                                    expansion[mode as usize][usize::from(zero)] += 1;
                                }
                            }
                        }
                    }
                    Err(error) => assert!(!error.0.is_empty()),
                }
                if exact_in_ok && crossed_two_ticks(&pool, zero, &input, false) {
                    crossed[0][usize::from(zero)] += 1;
                }
                if exact_in_ok {
                    counts[0][usize::from(zero)] += 1;
                    in_variants[usize::from(zero)][input_variant] += 1;
                }
                let variant = i % 4;
                let target = amount_for_variant(&pool, zero, i + mode as usize, variant);
                let exact_out_ok = assert_quote(
                    &pool,
                    &target,
                    zero,
                    true,
                    &format!("exact-out mode={mode} zero={zero} i={i}"),
                );
                if exact_out_ok {
                    counts[1][usize::from(zero)] += 1;
                    out_variants[usize::from(zero)][variant] += 1;
                }
            }
        }
    }
    for zero in [true, false] {
        assert!(counts[0][usize::from(zero)] >= 200);
        assert!(counts[1][usize::from(zero)] >= 200);
        assert!(crossed[0][usize::from(zero)] >= 50);
        assert!(in_variants[usize::from(zero)].iter().all(|n| *n >= 20));
        assert!(out_variants[usize::from(zero)].iter().all(|n| *n >= 50));
        assert!(cardinality_one[usize::from(zero)] >= 20);
        for mode in 0..3 {
            assert!(empty_gap[mode][usize::from(zero)] >= 20);
            assert!(expansion[mode][usize::from(zero)] >= 15);
            assert!(expansion_end[mode][usize::from(zero)] >= 15);
        }
        assert!(
            expansion
                .iter()
                .map(|row| row[usize::from(zero)])
                .sum::<usize>()
                >= 50
        );
        assert!(
            expansion_end
                .iter()
                .map(|row| row[usize::from(zero)])
                .sum::<usize>()
                >= 50
        );
        eprintln!(
            "slipstream zero_for_one={zero} exact-in={} exact-out={} crossed_two={} empty_gap={} empty_gap_by_mode={:?} exactin_variants={:?} exactout_variants={:?} expansion_nonterminal={} expansion_terminal={} expansion_by_mode={:?}/{:?} cardinality_one={}",
            counts[0][usize::from(zero)],
            counts[1][usize::from(zero)],
            crossed[0][usize::from(zero)],
            empty_gap.iter().map(|row| row[usize::from(zero)]).sum::<usize>(),
            empty_gap
                .iter()
                .map(|row| row[usize::from(zero)])
                .collect::<Vec<_>>(),
            in_variants[usize::from(zero)],
            out_variants[usize::from(zero)],
            expansion.iter().map(|row| row[usize::from(zero)]).sum::<usize>(),
            expansion_end.iter().map(|row| row[usize::from(zero)]).sum::<usize>(),
            expansion
                .iter()
                .map(|row| row[usize::from(zero)])
                .collect::<Vec<_>>(),
            expansion_end
                .iter()
                .map(|row| row[usize::from(zero)])
                .collect::<Vec<_>>(),
            cardinality_one[usize::from(zero)]
        );
    }
}

#[test]
fn slipstream_continuous_random_sequences() {
    let mut groups = 0;
    let mut successful = 0usize;
    let mut by_direction_mode = [[0usize; 3]; 2];
    for g in 0..100u64 {
        let mode = (g % 3) as u8;
        let mut production = random_pool(0x7100_0000 + g, mode, false);
        let mut reference_pool = production.clone();
        let steps = 4 + (g % 3) as usize;
        let mut group_success = 0usize;
        for step in 0..steps {
            let seed = field_seed(g, step as i32, 0xabc);
            let delta = seed % 5_001;
            production.slipstream_context.as_mut().unwrap().timestamp += delta;
            reference_pool
                .slipstream_context
                .as_mut()
                .unwrap()
                .timestamp += delta;
            refresh_views(&mut production);
            refresh_views(&mut reference_pool);
            let zero = seed & 1 == 0;
            let exact_out = seed & 2 == 0;
            let variant = (seed % 4) as usize;
            let input = if exact_out {
                amount(1_000 + seed % 1_000_000)
            } else if variant == 0 {
                amount(1_000 + seed % 1_000_000)
            } else {
                exact_in_variant(&production, zero, step + seed as usize, variant.min(2))
            };
            let origin = production
                .slipstream_context
                .as_ref()
                .unwrap()
                .view_origin
                .clone();
            let e = reference_quote(&reference_pool, &input, zero, exact_out, &origin);
            let a = if exact_out {
                slipstream_context::quote_exact_out(&production, &input, zero, &origin)
            } else {
                slipstream_context::quote_exact_in(&production, &input, zero, &origin)
            };
            match (e, a) {
                (Ok(e), Ok(a)) => {
                    assert_eq!(
                        serde_json::to_value(&a.next_pool).unwrap(),
                        serde_json::to_value(&e.next_pool).unwrap(),
                        "sequence g={g} step={step}"
                    );
                    production = a.next_pool;
                    reference_pool = e.next_pool;
                    group_success += 1;
                    successful += 1;
                    by_direction_mode[usize::from(zero)][mode as usize] += 1;
                }
                (Err(e), Err(a)) => {
                    assert_eq!(a.0, e);
                    let fallback = amount(1);
                    let fallback_e =
                        reference_quote(&reference_pool, &fallback, zero, false, &origin)
                            .unwrap_or_else(|error| {
                                panic!("sequence fallback reference error {error}")
                            });
                    let fallback_a =
                        slipstream_context::quote_exact_in(&production, &fallback, zero, &origin)
                            .unwrap_or_else(|error| {
                                panic!("sequence fallback production error {}", error.0)
                            });
                    assert_eq!(
                        serde_json::to_value(&fallback_a.next_pool).unwrap(),
                        serde_json::to_value(&fallback_e.next_pool).unwrap(),
                        "sequence fallback g={g} step={step}"
                    );
                    production = fallback_a.next_pool;
                    reference_pool = fallback_e.next_pool;
                    group_success += 1;
                    successful += 1;
                    by_direction_mode[usize::from(zero)][mode as usize] += 1;
                }
                (Ok(_), Err(a)) => panic!("sequence production error {}", a.0),
                (Err(e), Ok(_)) => panic!("sequence reference error {e}"),
            }
        }
        assert!(
            group_success >= 3,
            "sequence group {g} successful={group_success}"
        );
        groups += 1;
    }
    assert_eq!(groups, 100);
    assert!(successful >= 350);
    for zero in [true, false] {
        for mode in 0..3 {
            assert!(by_direction_mode[usize::from(zero)][mode] >= 50);
        }
    }
    eprintln!(
        "slipstream sequences successful={successful} by_direction_mode={by_direction_mode:?}"
    );
}

#[test]
fn slipstream_raw_balance_random_exact_and_minus_one_boundaries() {
    let mut exact = [0usize; 2];
    let mut rejected = [0usize; 2];
    for i in 0..80u64 {
        let pool = random_pool(0xa100_0000 + i, (i % 3) as u8, false);
        for zero in [true, false] {
            let origin = pool
                .slipstream_context
                .as_ref()
                .unwrap()
                .view_origin
                .clone();
            let candidates = [
                exact_in_variant(&pool, zero, i as usize, 0),
                exact_in_variant(&pool, zero, i as usize + 1, 1),
                Amount(BigUint::one() << 64usize),
                Amount(BigUint::one() << 96usize),
                Amount(BigUint::one() << 128usize),
                Amount(BigUint::one() << 192usize),
                amount_for(&pool, zero, i as usize + 5, false),
            ];
            let mut chosen: Option<(Amount, xone_protocol_math::Swap)> = None;
            for candidate in candidates {
                if chosen.is_none() {
                    match slipstream_context::quote_exact_in(&pool, &candidate, zero, &origin) {
                        Ok(q) if !q.amount_out.0.is_zero() => chosen = Some((candidate, q)),
                        Ok(_) => {}
                        Err(error) => assert!(!error.0.is_empty()),
                    }
                }
            }
            if chosen.is_some() {
                let (input, quote) = chosen.unwrap();
                let output = quote.amount_out.clone();
                let mut equal = pool.clone();
                if zero {
                    equal.slipstream_context.as_mut().unwrap().raw_balance1 = output.clone();
                } else {
                    equal.slipstream_context.as_mut().unwrap().raw_balance0 = output.clone();
                }
                match slipstream_context::quote_exact_in(&equal, &input, zero, &origin) {
                    Ok(_) => exact[usize::from(zero)] += 1,
                    Err(e) => panic!("exact raw balance rejected {}", e.0),
                }
                let mut short = pool.clone();
                let short_balance = &output.0 - 1u8;
                if zero {
                    short.slipstream_context.as_mut().unwrap().raw_balance1 = Amount(short_balance);
                } else {
                    short.slipstream_context.as_mut().unwrap().raw_balance0 = Amount(short_balance);
                }
                match slipstream_context::quote_exact_in(&short, &input, zero, &origin) {
                    Err(e) => {
                        assert_eq!(e.0, "SLIPSTREAM_RAW_BALANCE");
                        rejected[usize::from(zero)] += 1;
                    }
                    Ok(_) => panic!("raw balance minus one accepted"),
                }
            }
        }
    }
    for zero in [true, false] {
        assert!(exact[usize::from(zero)] >= 20);
        assert!(rejected[usize::from(zero)] >= 20);
    }
    eprintln!("slipstream raw boundaries exact={exact:?} minus_one={rejected:?}");
}

#[test]
fn slipstream_rejection_error_codes_are_exact() {
    let mut zero_input = 0;
    let mut zero_output = 0;
    let mut bad_profile = 0;
    let mut bad_lock = 0;
    let mut missing_context = 0;
    let mut bad_factory_fee = 0;
    let mut bad_module = 0;
    let mut bad_view = 0;
    let mut bad_origin = 0;
    let mut raw_balance = 0;
    for i in 0..10u64 {
        let pool = random_pool(0x8100_0000 + i, 1, true);
        let origin = pool
            .slipstream_context
            .as_ref()
            .unwrap()
            .view_origin
            .clone();
        match slipstream_context::quote_exact_in(&pool, &Amount::zero(), true, &origin) {
            Err(e) => assert_eq!(e.0, "ZERO_INPUT"),
            Ok(_) => panic!("zero exact-in accepted"),
        }
        match slipstream_context::quote_exact_out(&pool, &Amount::zero(), true, &origin) {
            Err(e) => assert_eq!(e.0, "EXACT_OUT_ZERO_OUTPUT"),
            Ok(_) => panic!("zero exact-out accepted"),
        }
        zero_input += 1;
        zero_output += 1;
        let mut profile = pool.clone();
        profile.token_behavior = "blocked".into();
        match slipstream_context::quote_exact_in(
            &profile,
            &amount_for(&pool, true, 0, false),
            true,
            &origin,
        ) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_CONTEXT_PROFILE"),
            Ok(_) => panic!("bad profile accepted"),
        }
        bad_profile += 1;
        let mut lock = pool.clone();
        lock.slipstream_context.as_mut().unwrap().unlocked = false;
        match slipstream_context::quote_exact_in(
            &lock,
            &amount_for(&pool, true, 0, false),
            true,
            &origin,
        ) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_CONTEXT_CODE_OR_LOCK"),
            Ok(_) => panic!("locked pool accepted"),
        }
        bad_lock += 1;
        let mut missing = pool.clone();
        missing.slipstream_context = None;
        match slipstream_context::quote_exact_in(&missing, &amount(1), true, &origin) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_CONTEXT_REQUIRED"),
            Ok(_) => panic!("missing context accepted"),
        }
        missing_context += 1;
        let mut factory_fee = pool.clone();
        factory_fee
            .slipstream_context
            .as_mut()
            .unwrap()
            .factory_default_fee = 0;
        match slipstream_context::quote_exact_in(&factory_fee, &amount(1), true, &origin) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_FACTORY_FEE_RANGE"),
            Ok(_) => panic!("bad factory fee accepted"),
        }
        bad_factory_fee += 1;
        let mut module = pool.clone();
        module
            .slipstream_context
            .as_mut()
            .unwrap()
            .swap_fee_module
            .kind = "other".into();
        match slipstream_context::quote_exact_in(&module, &amount(1), true, &origin) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_ZERO_IDENTITY"),
            Ok(_) => panic!("bad module accepted"),
        }
        bad_module += 1;
        let mut view = pool.clone();
        view.slipstream_context.as_mut().unwrap().view_swap_fee ^= 1;
        match slipstream_context::quote_exact_in(&view, &amount(1), true, &origin) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_CURRENT_FEE_VIEW_MISMATCH"),
            Ok(_) => panic!("bad fee view accepted"),
        }
        bad_view += 1;
        match slipstream_context::quote_exact_in(&pool, &amount(1), true, ZERO) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_ORIGIN_ADDRESS"),
            Ok(_) => panic!("zero origin accepted"),
        }
        bad_origin += 1;
        let mut raw_probe: Option<(bool, Amount)> = None;
        for zero_direction in [true, false] {
            let candidates = [
                amount_for(&pool, zero_direction, 0, false),
                amount_for(&pool, zero_direction, 3, false),
                amount(1u64 << 32),
                Amount(BigUint::one() << 64usize),
                Amount(BigUint::one() << 96usize),
            ];
            for candidate in candidates {
                if raw_probe.is_none() {
                    match slipstream_context::quote_exact_in(
                        &pool,
                        &candidate,
                        zero_direction,
                        &origin,
                    ) {
                        Ok(probe) if !probe.amount_out.0.is_zero() => {
                            raw_probe = Some((zero_direction, candidate))
                        }
                        _ => {}
                    }
                }
            }
        }
        let (raw_zero, raw_input) = raw_probe.expect("no positive raw-balance probe");
        let mut balance = pool.clone();
        if raw_zero {
            balance.slipstream_context.as_mut().unwrap().raw_balance1 = Amount::zero();
        } else {
            balance.slipstream_context.as_mut().unwrap().raw_balance0 = Amount::zero();
        }
        match slipstream_context::quote_exact_in(&balance, &raw_input, raw_zero, &origin) {
            Err(e) => assert_eq!(e.0, "SLIPSTREAM_RAW_BALANCE"),
            Ok(_) => panic!("insufficient raw balance accepted"),
        }
        raw_balance += 1;
    }
    assert_eq!(
        (
            zero_input,
            zero_output,
            bad_profile,
            bad_lock,
            missing_context,
            bad_factory_fee,
            bad_module,
            bad_view,
            bad_origin,
            raw_balance
        ),
        (10, 10, 10, 10, 10, 10, 10, 10, 10, 10)
    );
}

#[test]
fn slipstream_fee_module_and_observation_modes_are_randomized() {
    let mut modes = BTreeSet::new();
    let mut stakes = [0usize; 3];
    let mut rings = [0usize; 3];
    let mut module_counts = [0usize; 3];
    let mut reward_phases = [0usize; 3];
    let mut reward_capped = 0usize;
    let mut reward_uncapped = 0usize;
    let mut interpolated_observe = 0usize;
    for i in 0..180u64 {
        let mode = (i % 3) as u8;
        let pool = random_pool(0x9100_0000 + i, mode, false);
        let s = pool.slipstream_context.as_ref().unwrap();
        pool.slipstream_context
            .as_ref()
            .unwrap()
            .validate_pool(&pool)
            .unwrap();
        modes.insert(s.swap_fee_module.kind.clone());
        match s.swap_fee_module.kind.as_str() {
            "none" => module_counts[0] += 1,
            "custom" => module_counts[1] += 1,
            "dynamic" => module_counts[2] += 1,
            _ => panic!("unexpected module kind"),
        }
        let phase = if s.period_finish.0 < BigUint::from(s.timestamp) {
            0
        } else if s.period_finish.0 == BigUint::from(s.timestamp) {
            1
        } else {
            2
        };
        reward_phases[phase] += 1;
        let elapsed = (s.timestamp as u32).wrapping_sub(s.last_updated);
        if s.reward_rate.0.clone() * elapsed > s.reward_reserve.0 {
            reward_capped += 1;
        } else {
            reward_uncapped += 1;
        }
        if s.swap_fee_module.kind == "dynamic" {
            let d = s.swap_fee_module.dynamic.as_ref().unwrap();
            if observation_requires_interpolation(s, d.seconds_ago) {
                assert!(observe_ref(s, d.seconds_ago).is_ok());
                interpolated_observe += 1;
            }
        }
        stakes[mode as usize] += 1;
        rings[usize::from(s.observation_cardinality == s.observation_cardinality_next)] += 1;
        assert_eq!(s.view_swap_fee, swap_fee_ref(s, &s.view_origin).unwrap());
        assert_eq!(s.view_unstaked_fee, unstaked_fee_ref(s).unwrap());
    }
    assert_eq!(stakes, [60, 60, 60]);
    assert!(module_counts.iter().all(|n| *n >= 60));
    assert_eq!(reward_phases, [60, 60, 60]);
    assert!(reward_capped >= 30);
    assert!(reward_uncapped >= 30);
    assert!(interpolated_observe >= 30);
    assert!(modes.contains("none") && modes.contains("custom") && modes.contains("dynamic"));
    assert!(rings.iter().sum::<usize>() == 180);
    eprintln!(
        "slipstream modes={module_counts:?} stakes={stakes:?} reward_phases={reward_phases:?} reward_capped={reward_capped} reward_uncapped={reward_uncapped} interpolated_observe={interpolated_observe} rings={rings:?}"
    );
}

fn slipstream_log_target(max: &BigUint, seed: &mut u64) -> BigUint {
    assert!(!max.is_zero());
    *seed = (*seed)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let bits = max.bits() as usize;
    let exponent = (*seed as usize) % bits.max(1);
    let base = BigUint::one() << exponent;
    if base >= *max {
        return max.clone();
    }
    *seed = (*seed)
        .wrapping_mul(6_364_136_223_846_793_005)
        .wrapping_add(1_442_695_040_888_963_407);
    let span = max - &base + BigUint::one();
    base + (BigUint::from(*seed) % span)
}

#[test]
fn slipstream_arbitrary_exact_out_targets_have_independent_minimums() {
    let mut seed = 0x5eed_51a_u64;
    let mut successes = [0usize; 2];
    let mut rejected = [0usize; 2];
    for zero in [true, false] {
        let mut valid_states = 0usize;
        let mut state_index = 0u64;
        while valid_states < 40 {
            state_index += 1;
            let pool = random_pool(
                0x9a00_0000u64 + state_index * 17 + u64::from(zero),
                (state_index % 3) as u8,
                false,
            );
            let curve = curve_for(&pool);
            let capacity = Path::new(&curve, zero)
                .boundaries()
                .into_iter()
                .map(|(_, output)| output)
                .max()
                .unwrap_or_else(BigUint::one);
            let origin = pool
                .slipstream_context
                .as_ref()
                .unwrap()
                .view_origin
                .clone();
            let mut maximum = capacity;
            while maximum > BigUint::from(2u8)
                && reference_quote(&pool, &Amount(maximum.clone()), zero, true, &origin).is_err()
            {
                maximum -= 1u8;
            }
            if maximum <= BigUint::from(2u8) {
                continue;
            }
            valid_states += 1;
            let targets = [
                BigUint::one(),
                BigUint::from(2u8),
                slipstream_log_target(&maximum, &mut seed),
                slipstream_log_target(&maximum, &mut seed),
                maximum.clone(),
                &maximum + 1u8,
            ];
            for target in targets {
                let expected = reference_quote(&pool, &Amount(target.clone()), zero, true, &origin);
                let actual = slipstream_context::quote_exact_out(
                    &pool,
                    &Amount(target.clone()),
                    zero,
                    &origin,
                );
                match (expected, actual) {
                    (Ok(reference), Ok(production)) => {
                        assert_eq!(production.amount_out, reference.amount_out);
                        assert_eq!(production.consumed_in, reference.consumed_in);
                        assert_eq!(production.next_pool, reference.next_pool);
                        assert!(production.amount_out.0 >= target);
                        let predecessor = if production.consumed_in.0.is_zero() {
                            None
                        } else {
                            Some(&production.consumed_in.0 - 1u8)
                        };
                        if let Some(predecessor) = predecessor {
                            let previous_ref = reference_quote(
                                &pool,
                                &Amount(predecessor.clone()),
                                zero,
                                false,
                                &origin,
                            );
                            let previous_actual = slipstream_context::quote_exact_in(
                                &pool,
                                &Amount(predecessor),
                                zero,
                                &origin,
                            );
                            match (previous_ref, previous_actual) {
                                (Ok(reference), Ok(production)) => {
                                    assert_eq!(production.amount_out, reference.amount_out);
                                    assert_eq!(production.next_pool, reference.next_pool);
                                    if production.amount_out.0 >= target {
                                        // V3 SwapMath can plateau at an inclusive
                                        // tick boundary.  The independent model
                                        // records the same one-atom predecessor,
                                        // so the permitted non-minimality is one
                                        // input atom.
                                        assert_eq!(production.amount_out.0, target);
                                    }
                                }
                                (Err(reference), Err(production)) => {
                                    assert_eq!(reference, production.0);
                                    assert!(matches!(
                                        reference.as_str(),
                                        "ZERO_INPUT" | "V3_NO_ACTIVE_LIQUIDITY"
                                    ));
                                }
                                (reference, production) => {
                                    panic!("slipstream predecessor mismatch {reference:?} {production:?}")
                                }
                            }
                        }
                        successes[usize::from(zero)] += 1;
                    }
                    (Err(reference), Err(production)) => {
                        assert_eq!(reference, production.0);
                        rejected[usize::from(zero)] += 1;
                    }
                    (reference, production) => {
                        panic!("slipstream exact-out mismatch {reference:?} {production:?}")
                    }
                }
            }
        }
        assert!(successes[usize::from(zero)] >= 150);
        eprintln!(
            "slipstream arbitrary zero_for_one={zero} successes={} rejected={}",
            successes[usize::from(zero)],
            rejected[usize::from(zero)]
        );
    }
}
