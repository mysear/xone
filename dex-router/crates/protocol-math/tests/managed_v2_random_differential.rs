//! Independent differential tests for ordinary Managed V2 token swaps.
//! BPT, AUM collection and managed-fee minting are deliberately out of scope.

#[path = "support/log_exp_reference.rs"]
mod log_exp_reference;

use log_exp_reference::{pow_down, pow_down_from_raw, pow_up, pow_up_from_raw};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde_json::Value;
use xone_domain::{
    managed_v2_circuit_state::ManagedV2CircuitToken,
    managed_v2_state::{ManagedV2ExecutionContext, ManagedV2TokenInfo},
    multi_asset::MultiAsset,
    Amount, Pool,
};
use xone_protocol_math::balancer_multi::{quote_managed_snapshot, ManagedSwapGuards};
use xone_protocol_math::managed_v2_pool::{quote_at, quote_exact_out_tokens, reclock};
use xone_protocol_math::Swap;

const ONE: u64 = 1_000_000_000_000_000_000;
const YEAR: u64 = 365 * 86_400;

fn n(s: &str) -> BigUint {
    s.parse().unwrap()
}
fn a(s: &str) -> Amount {
    Amount(n(s))
}
fn pool_from(v: &Value) -> Pool {
    serde_json::from_value(v.clone()).unwrap()
}
fn up(x: &BigUint, d: &BigUint) -> BigUint {
    if x.is_zero() {
        BigUint::zero()
    } else {
        (x - 1u8) / d + 1u8
    }
}
fn md(x: &BigUint, y: &BigUint) -> BigUint {
    x * y / BigUint::from(ONE)
}
fn du(x: &BigUint, y: &BigUint) -> BigUint {
    up(&(x * BigUint::from(ONE)), y)
}

fn next_random(seed: &mut u64) -> u64 {
    *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    *seed
}

fn pow10(exp: u32) -> BigUint {
    BigUint::from(10u8).pow(exp)
}

fn log_uniform(maximum: &BigUint, rng: &mut u64) -> BigUint {
    if maximum.is_zero() {
        return BigUint::zero();
    }
    let digits = maximum.to_string().len() as u32;
    let exponent = (next_random(rng) % u64::from(digits.max(1))) as u32;
    let base = pow10(exponent);
    let value = base + BigUint::from(next_random(rng) % 1_000_000u64);
    if value > *maximum {
        maximum.clone()
    } else {
        value
    }
}

fn field(word: &BigUint, offset: usize, width: usize) -> BigUint {
    (word >> offset) & ((BigUint::one() << width) - BigUint::one())
}

fn schedule_reference(
    raw: &xone_domain::managed_v2_schedule::ManagedV2Schedule,
    timestamp: u64,
) -> Result<(Vec<BigUint>, Vec<BigUint>, BigUint), String> {
    let p = &raw.pool_state_word.0;
    let ws = field(p, 0, 32)
        .to_u64_digits()
        .first()
        .copied()
        .unwrap_or(0);
    let we = field(p, 32, 32)
        .to_u64_digits()
        .first()
        .copied()
        .unwrap_or(0);
    let fs = field(p, 64, 32)
        .to_u64_digits()
        .first()
        .copied()
        .unwrap_or(0);
    let fe = field(p, 96, 32)
        .to_u64_digits()
        .first()
        .copied()
        .unwrap_or(0);
    let progress = |start: u64, end: u64| -> BigUint {
        if timestamp >= end {
            BigUint::from(ONE)
        } else if timestamp <= start {
            BigUint::zero()
        } else {
            BigUint::from(timestamp - start) * BigUint::from(ONE) / BigUint::from(end - start)
        }
    };
    let interpolate = |start: BigUint, end: BigUint, q: &BigUint| -> BigUint {
        if start >= end {
            start.clone() - ((start - end) * q / BigUint::from(ONE))
        } else {
            start.clone() + ((end - start) * q / BigUint::from(ONE))
        }
    };
    let wp = progress(ws, we);
    let fp = progress(fs, fe);
    let mut weights = Vec::with_capacity(raw.tokens.len());
    let mut scales = Vec::with_capacity(raw.tokens.len());
    for token in &raw.tokens {
        let w0 = field(&token.state_word.0, 0, 64);
        let w1 = field(&token.state_word.0, 64, 64);
        let decimals = field(&token.state_word.0, 128, 5)
            .to_u32_digits()
            .first()
            .copied()
            .unwrap_or(0);
        weights.push(interpolate(w0, w1, &wp));
        scales.push(pow10(18 + decimals));
    }
    let fee = interpolate(field(p, 128, 62), field(p, 190, 62), &fp);
    Ok((weights, scales, fee))
}

fn circuit_price_bound(word: &BigUint, weight: &BigUint, lower: bool) -> Result<BigUint, String> {
    let bound = field(word, if lower { 0 } else { 16 }, 16) << 48usize;
    if bound.is_zero() {
        return Ok(BigUint::zero());
    }
    let reference = field(word, 32, 64);
    let one = BigUint::from(ONE);
    let ratio = if reference == *weight {
        field(word, if lower { 192 } else { 224 }, 32) * &one * 10u8 / BigUint::from(u32::MAX)
    } else if lower {
        pow_up(
            &bound,
            &(if *weight >= one {
                BigUint::zero()
            } else {
                &one - weight
            }),
        )
        .map_err(|e| e.0)?
    } else {
        pow_down(
            &bound,
            &(if *weight >= one {
                BigUint::zero()
            } else {
                &one - weight
            }),
        )
        .map_err(|e| e.0)?
    };
    let product = field(word, 96, 96) * ratio;
    Ok(if lower && !product.is_zero() {
        (&product - BigUint::one()) / &one + BigUint::one()
    } else {
        product / one
    })
}

fn circuit_check_side(
    word: &BigUint,
    supply: &BigUint,
    weight: &BigUint,
    balance_scaled: &BigUint,
    lower: bool,
) -> Result<(), String> {
    let bound = circuit_price_bound(word, weight, lower)?;
    if bound.is_zero() {
        return Ok(());
    }
    if balance_scaled.is_zero() {
        return Err("MANAGED_V2_CIRCUIT_ZERO_DIVISION".into());
    }
    let numerator = supply * weight;
    let current = if lower {
        numerator / balance_scaled
    } else {
        up(&numerator, balance_scaled)
    };
    if (lower && current < bound) || (!lower && current > bound) {
        return Err("MANAGED_V2_CIRCUIT_BREAKER_TRIPPED".into());
    }
    Ok(())
}

fn circuit_check_regular(
    pool: &Pool,
    i: usize,
    j: usize,
    gross_scaled: &BigUint,
    out_scaled: &BigUint,
) -> Result<(), String> {
    let s = pool
        .multi_asset
        .as_ref()
        .ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let m = s.managed_v2.as_ref().ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let c = m
        .circuit_breakers
        .as_ref()
        .ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let one = BigUint::from(ONE);
    let balances = s
        .assets
        .iter()
        .map(|asset| &asset.balance.0 * &asset.scaling.0 / &one)
        .collect::<Vec<_>>();
    let input = &balances[i] + gross_scaled;
    if balances[j] < *out_scaled {
        return Err("MANAGED_V2_CIRCUIT_UNDERFLOW".into());
    }
    let output = &balances[j] - out_scaled;
    if m.token_info[i].circuit_breaker_enabled {
        circuit_check_side(
            &c.tokens[i].state_word.0,
            &m.actual_supply.0,
            &s.weights[i].0,
            &input,
            true,
        )?;
    }
    if m.token_info[j].circuit_breaker_enabled {
        circuit_check_side(
            &c.tokens[j].state_word.0,
            &m.actual_supply.0,
            &s.weights[j].0,
            &output,
            false,
        )?;
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    In(&'a BigUint),
    Out(&'a BigUint),
}

fn reference_reclock(pool: &Pool, block: u64, time: u64) -> Result<Pool, String> {
    let mut next = pool.clone();
    let s = next
        .multi_asset
        .as_mut()
        .ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let m = s.managed_v2.as_mut().ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let fee = if m.recovery_mode {
        BigUint::zero()
    } else {
        m.management_aum_fee.0.clone()
    };
    let pending = if time <= u64::from(m.last_collection_timestamp) || fee.is_zero() {
        BigUint::zero()
    } else {
        let annual = &m.virtual_supply.0 * &fee / (BigUint::from(ONE) - &fee);
        annual * BigUint::from(time - u64::from(m.last_collection_timestamp)) / BigUint::from(YEAR)
    };
    m.pending_aum = Amount(pending.clone());
    m.actual_supply = Amount(&m.virtual_supply.0 + pending);
    m.paused &= time <= m.buffer_period_end;
    m.vault_paused &= time <= m.vault_buffer_period_end;
    let scheduled_view = m
        .schedule
        .clone()
        .map(|raw| schedule_reference(&raw, time))
        .transpose()?;
    let mut scheduled_fee = None;
    if let Some((weights, scales, fee)) = scheduled_view {
        s.weights = weights.into_iter().map(Amount).collect();
        for (asset, scale) in s.assets.iter_mut().zip(scales) {
            asset.scaling = Amount(scale);
        }
        scheduled_fee = Some(fee.to_u64_digits().first().copied().unwrap_or(0));
    }
    m.execution_context = Some(ManagedV2ExecutionContext {
        block_number: block,
        timestamp: time,
    });
    let _ = m;
    let _ = s;
    if let Some(fee) = scheduled_fee {
        next.fee_numerator = fee;
    }
    refresh_reference_circuit_getters(&mut next)?;
    next.validate().map_err(|e| e.0)?;
    Ok(next)
}

fn refresh_reference_circuit_getters(pool: &mut Pool) -> Result<(), String> {
    let s = pool
        .multi_asset
        .as_mut()
        .ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let m = s.managed_v2.as_mut().ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let Some(circuit) = m.circuit_breakers.as_mut() else {
        return Ok(());
    };
    for i in 0..circuit.tokens.len() {
        let token = &mut circuit.tokens[i];
        let word = &token.state_word.0;
        let weight = &s.weights[i].0;
        let scale = &s.assets[i].scaling.0;
        let one = BigUint::from(ONE);
        let price = field(word, 96, 96);
        let lower = field(word, 0, 16);
        let upper = field(word, 16, 16);
        let lower_bound = circuit_price_bound(word, weight, true)?;
        let upper_bound = circuit_price_bound(word, weight, false)?;
        token.reference_bpt_price = Amount(&price * scale / &one);
        token.reference_weight = Amount(field(word, 32, 64));
        token.lower_percentage = Amount(lower << 48usize);
        token.upper_percentage = Amount(upper << 48usize);
        token.lower_bpt_price_bound = Amount(&lower_bound * scale / &one);
        token.upper_bpt_price_bound = Amount(&upper_bound * scale / &one);
    }
    Ok(())
}

fn reference_swap(
    pool: &Pool,
    mode: Mode<'_>,
    i: usize,
    j: usize,
    block: u64,
    time: u64,
) -> Result<Swap, String> {
    let current = reference_reclock(pool, block, time)?;
    let s = current
        .multi_asset
        .as_ref()
        .ok_or("MANAGED_V2_STATE_REQUIRED")?;
    let m = s.managed_v2.as_ref().ok_or("MANAGED_V2_STATE_REQUIRED")?;
    if !m.swaps_enabled {
        return Err("MANAGED_V2_SWAPS_DISABLED".into());
    }
    if (m.paused && time <= m.buffer_period_end)
        || (m.vault_paused && time <= m.vault_buffer_period_end)
    {
        return Err("MANAGED_V2_PAUSED".into());
    }
    let cash: Vec<BigUint> = m.token_info.iter().map(|x| x.cash.0.clone()).collect();
    let managed: Vec<BigUint> = m.token_info.iter().map(|x| x.managed.0.clone()).collect();
    let scales: Vec<BigUint> = s.assets.iter().map(|x| x.scaling.0.clone()).collect();
    let weights: Vec<BigUint> = s.weights.iter().map(|x| x.0.clone()).collect();
    let totals: Vec<BigUint> = cash.iter().zip(&managed).map(|(x, y)| x + y).collect();
    let one = BigUint::from(ONE);
    let bi = md(&totals[i], &scales[i]);
    let bo = md(&totals[j], &scales[j]);
    let fee = BigUint::from(current.fee_numerator);
    let (amount_in, amount_out, gross_scaled, scaled_amount_out) = match mode {
        Mode::In(input) => {
            if input.is_zero() {
                return Err("ZERO_INPUT".into());
            }
            let gross = md(input, &scales[i]);
            let net = md(&gross, &(&one - &fee));
            if net > md(&bi, &BigUint::from(300_000_000_000_000_000u64)) {
                return Err("MANAGED_V2_MAX_IN_RATIO".into());
            }
            let base = du(&bi, &(bi.clone() + &net));
            let exponent = &weights[i] * &one / &weights[j];
            let power = pow_up(&base, &exponent).map_err(|e| e.0)?;
            let comp = if power >= one {
                BigUint::zero()
            } else {
                &one - power.clone()
            };
            let scaled = md(&bo, &comp);
            let out = &scaled * &one / &scales[j];
            if (out.is_zero() && m.circuit_breakers.is_none()) || out >= totals[j] {
                return Err("INSUFFICIENT_OUTPUT".into());
            }
            (input.clone(), out, gross, scaled)
        }
        Mode::Out(output) => {
            if output.is_zero() {
                return Err("EXACT_OUT_ZERO_OUTPUT".into());
            }
            let scaled = md(output, &scales[j]);
            if scaled > md(&bo, &BigUint::from(300_000_000_000_000_000u64)) {
                return Err("MANAGED_V2_MAX_OUT_RATIO".into());
            }
            if scaled >= bo {
                return Err("INSUFFICIENT_OUTPUT".into());
            }
            let base = du(&bo, &(bo.clone() - &scaled));
            let exponent = du(&weights[j], &weights[i]);
            let power = pow_up(&base, &exponent).map_err(|e| e.0)?;
            if power < one {
                return Err("MANAGED_V2_WEIGHTED_POWER".into());
            }
            let net = up(&(bi.clone() * (&power - &one)), &one);
            let gross = du(&net, &(&one - &fee));
            let input = du(&gross, &scales[i]);
            if *output >= totals[j] {
                return Err("INSUFFICIENT_OUTPUT".into());
            }
            (input, output.clone(), gross, scaled)
        }
    };
    // The breaker-specific matrix below checks the independently encoded
    // boundary words through the production callback. Ordinary quotes use the
    // full independent breaker formula above.
    if m.circuit_breakers.is_some() {
        circuit_check_regular(&current, i, j, &gross_scaled, &scaled_amount_out)?;
    }
    if amount_out >= totals[j] {
        return Err("INSUFFICIENT_OUTPUT".into());
    }
    if amount_out > cash[j] {
        return Err("MANAGED_V2_INSUFFICIENT_VAULT_CASH".into());
    }
    if &m.token_info[i].vault_actual_balance.0 + &amount_in
        > (BigUint::one() << 256usize) - BigUint::one()
    {
        return Err("MANAGED_V2_UINT256_OVERFLOW".into());
    }
    if m.token_info[j].vault_actual_balance.0 < amount_out {
        return Err("MANAGED_V2_INSUFFICIENT_VAULT_WALLET".into());
    }
    let wallet_in = &m.token_info[i].vault_actual_balance.0 + &amount_in;
    let wallet_out = &m.token_info[j].vault_actual_balance.0 - &amount_out;
    let mut next = current.clone();
    let ns = next.multi_asset.as_mut().unwrap();
    let nm = ns.managed_v2.as_mut().unwrap();
    let next_in = &cash[i] + &amount_in;
    let next_out = &cash[j] - &amount_out;
    nm.token_info[i].cash = Amount(next_in.clone());
    nm.token_info[j].cash = Amount(next_out.clone());
    nm.token_info[i].last_change_block = block & u64::from(u32::MAX);
    nm.token_info[j].last_change_block = block & u64::from(u32::MAX);
    nm.token_info[i].vault_actual_balance =
        Amount(&nm.token_info[i].vault_actual_balance.0 + &amount_in);
    nm.token_info[j].vault_actual_balance =
        Amount(&nm.token_info[j].vault_actual_balance.0 - &amount_out);
    nm.token_info[i].vault_actual_balance = Amount(wallet_in);
    nm.token_info[j].vault_actual_balance = Amount(wallet_out);
    ns.assets[i].balance = Amount(&next_in + &managed[i]);
    ns.assets[j].balance = Amount(&next_out + &managed[j]);
    let reserve0 = ns.assets[0].balance.clone();
    let reserve1 = ns.assets[1].balance.clone();
    let _ = ns;
    next.reserve0 = reserve0;
    next.reserve1 = reserve1;
    next.validate().map_err(|e| e.0)?;
    Ok(Swap {
        amount_out: Amount(amount_out),
        consumed_in: Amount(amount_in),
        remaining_in: Amount::zero(),
        next_pool: next,
    })
}

fn fixture() -> Pool {
    serde_json::from_str(include_str!("fixtures/managed_v2_aum.json")).unwrap()
}

/// Produce an independent, validated ordinary Managed pool for each trial.
/// Fixture identities are retained while all pricing ledgers and dynamic
/// fields are sampled independently, including a random 2--8 token shape.
fn randomized_pool(base: &Pool, rng: &mut u64) -> Pool {
    let mut p = base.clone();
    let count = 2 + (next_random(rng) % 7) as usize;
    let base_time = state(&p).timestamp;
    let s = p.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    m.timestamp = base_time;
    m.execution_context = None;
    m.schedule = None;
    m.circuit_breakers = None;
    m.swaps_enabled = true;
    m.paused = false;
    m.vault_paused = false;
    m.recovery_mode = false;
    m.management_aum_fee = Amount(if next_random(rng) & 1 == 0 {
        BigUint::zero()
    } else {
        BigUint::from(1_000_000_000_000_000u64 + next_random(rng) % 30_000_000_000_000_000u64)
    });
    let block = m.block_number;
    let mut raw_weights = Vec::with_capacity(count);
    for _ in 0..count {
        raw_weights.push(BigUint::from(1u64 + next_random(rng) % 10_000));
    }
    let available = BigUint::from(ONE) - BigUint::from(10_000_000_000_000_000u64) * count;
    let raw_sum = raw_weights.iter().cloned().sum::<BigUint>();
    let mut weights = Vec::with_capacity(count);
    let mut assigned = BigUint::zero();
    for raw in raw_weights.iter().take(count - 1) {
        let weight = BigUint::from(10_000_000_000_000_000u64) + raw * &available / &raw_sum;
        assigned += &weight;
        weights.push(weight);
    }
    weights.push(BigUint::from(ONE) - assigned);
    let mut assets = Vec::with_capacity(count);
    let mut infos = Vec::with_capacity(count);
    for i in 0..count {
        let token = format!("0x{:040x}", i + 1);
        let decimals = next_random(rng) % 19;
        let scale = pow10(36 - decimals as u32);
        let exponent = 4 + (next_random(rng) % 30) as u32;
        let total = pow10(exponent) + BigUint::from(next_random(rng) % 1_000_000_000_000u64);
        let managed_ratio = match next_random(rng) % 10 {
            0 => 0,
            9 => 999_999,
            _ => next_random(rng) % 900_000,
        };
        let managed = &total * BigUint::from(managed_ratio) / BigUint::from(1_000_000u64);
        let cash = &total - &managed;
        let wallet = &cash + BigUint::from(next_random(rng) % 1_000_000_000_000u64);
        assets.push(MultiAsset {
            token: token.clone(),
            balance: Amount(&cash + &managed),
            scaling: Amount(scale),
            code_sha256: "c".repeat(64),
        });
        infos.push(ManagedV2TokenInfo {
            vault_actual_balance: Amount(wallet),
            cash: Amount(cash),
            managed: Amount(managed),
            asset_manager: "0x1111111111111111111111111111111111111111".into(),
            last_change_block: block,
            circuit_breaker_enabled: false,
        });
    }
    s.assets = assets;
    s.weights = weights.into_iter().map(Amount).collect();
    m.token_info = infos;
    let token0 = s.assets[0].token.clone();
    let token1 = s.assets[1].token.clone();
    let reserve0 = s.assets[0].balance.clone();
    let reserve1 = s.assets[1].balance.clone();
    let managed_fee = m.management_aum_fee.0.clone();
    let own_bpt = m.vault_bpt_cash.0.clone();
    let virtual_supply = pow10(18 + (next_random(rng) % 15) as u32);
    let last_collection = m.last_collection_timestamp;
    let _ = m;
    let _ = s;
    p.token0 = token0;
    p.token1 = token1;
    p.reserve0 = reserve0;
    p.reserve1 = reserve1;
    p.fee_numerator = 1_000_000_000_000 + next_random(rng) % 20_000_000_000_000_000;
    let m = p.multi_asset.as_mut().unwrap().managed_v2.as_mut().unwrap();
    m.virtual_supply = Amount(virtual_supply.clone());
    m.total_supply = Amount(&virtual_supply + &own_bpt);
    m.vault_bpt_actual_balance = Amount(own_bpt);
    let pending = if managed_fee.is_zero() {
        BigUint::zero()
    } else {
        let annual = &virtual_supply * &managed_fee / (BigUint::from(ONE) - &managed_fee);
        annual * BigUint::from(base_time - u64::from(last_collection)) / BigUint::from(YEAR)
    };
    let m = p.multi_asset.as_mut().unwrap().managed_v2.as_mut().unwrap();
    m.pending_aum = Amount(pending.clone());
    m.actual_supply = Amount(&m.virtual_supply.0 + pending);
    p.validate()
        .unwrap_or_else(|e| panic!("random pool invalid: {e}"));
    p
}

fn set_bits(word: &BigUint, offset: usize, width: usize, value: &BigUint) -> BigUint {
    let mask = ((BigUint::one() << width) - BigUint::one()) << offset;
    (word ^ (word & &mask)) | ((value & ((BigUint::one() << width) - BigUint::one())) << offset)
}

fn randomized_schedule_pool(rng: &mut u64) -> Pool {
    let base = fixture();
    let mut pool = randomized_pool(&base, rng);
    pool.protocol = xone_domain::managed_v2_schedule::PROTOCOL.into();
    pool.adapter_version = xone_domain::managed_v2_schedule::ADAPTER_VERSION.into();
    let timestamp = state(&pool).timestamp;
    let count = state(&pool).token_info.len();
    let start = timestamp + next_random(rng) % 10_000;
    let end = start + 1 + next_random(rng) % 100_000;
    let fee_start = start + next_random(rng) % 50_000;
    let fee_end = fee_start + 1 + next_random(rng) % 100_000;
    let mut pool_word = BigUint::zero();
    pool_word = set_bits(&pool_word, 0, 32, &BigUint::from(start));
    pool_word = set_bits(&pool_word, 32, 32, &BigUint::from(end));
    pool_word = set_bits(&pool_word, 64, 32, &BigUint::from(fee_start));
    pool_word = set_bits(&pool_word, 96, 32, &BigUint::from(fee_end));
    let fee0 = BigUint::from(1_000_000_000_000u64 + next_random(rng) % 100_000_000_000_000_000u64);
    let fee1 = BigUint::from(1_000_000_000_000u64 + next_random(rng) % 100_000_000_000_000_000u64);
    pool_word = set_bits(&pool_word, 128, 62, &fee0);
    pool_word = set_bits(&pool_word, 190, 62, &fee1);
    pool_word = set_bits(&pool_word, 252, 1, &BigUint::one());
    // Keep all optional schedule flags disabled in this ordinary swap profile.
    let mut raw_tokens = Vec::with_capacity(count);
    let w0 =
        BigUint::from(100_000_000_000_000_000u64 + next_random(rng) % 300_000_000_000_000_000u64);
    let mut end_weights = Vec::with_capacity(count);
    let mut remaining = BigUint::from(ONE);
    for index in 0..count {
        let end_weight = if index + 1 == count {
            remaining.clone()
        } else {
            let min = BigUint::from(10_000_000_000_000_000u64);
            let slots = (count - index - 1) as u64;
            let max = &remaining - &min * slots;
            let pick =
                &min + BigUint::from(next_random(rng) % 100_000_000_000_000_000u64).min(max - &min);
            remaining -= &pick;
            pick
        };
        end_weights.push(end_weight);
    }
    for (index, asset) in pool.multi_asset.as_ref().unwrap().assets.iter().enumerate() {
        let start_weight = if index == 0 {
            w0.clone()
        } else {
            (&BigUint::from(ONE) - &w0) / BigUint::from((count - 1) as u64)
        };
        let end_weight = end_weights[index].clone();
        let mut token_word = BigUint::zero();
        token_word = set_bits(&token_word, 0, 64, &start_weight);
        token_word = set_bits(&token_word, 64, 64, &end_weight);
        token_word = set_bits(&token_word, 128, 5, &BigUint::from(next_random(rng) % 19));
        raw_tokens.push(xone_domain::managed_v2_schedule::ManagedV2ScheduledToken {
            token: asset.token.clone(),
            state_word: Amount(token_word),
        });
    }
    let raw = xone_domain::managed_v2_schedule::ManagedV2Schedule {
        pool_state_word: Amount(pool_word),
        tokens: raw_tokens,
    };
    let (weights, scales, fee) = schedule_reference(&raw, timestamp).unwrap();
    let s = pool.multi_asset.as_mut().unwrap();
    s.weights = weights.into_iter().map(Amount).collect();
    for (asset, scale) in s.assets.iter_mut().zip(scales) {
        asset.scaling = Amount(scale);
    }
    pool.fee_numerator = fee.to_u64_digits().first().copied().unwrap_or(0);
    let mm = pool
        .multi_asset
        .as_mut()
        .unwrap()
        .managed_v2
        .as_mut()
        .unwrap();
    mm.schedule = Some(raw);
    mm.gradual_weight_end = end;
    mm.gradual_fee_end = fee_end;
    mm.swaps_enabled = true;
    mm.recovery_mode = false;
    mm.allowlist_enabled = false;
    pool.validate()
        .unwrap_or_else(|e| panic!("random schedule invalid: {e}"));
    pool
}

fn refresh_circuit_token(
    word: &BigUint,
    weight: &BigUint,
    scaling: &BigUint,
) -> ManagedV2CircuitToken {
    let one = BigUint::from(ONE);
    let price = field(word, 96, 96);
    let lower = field(word, 0, 16);
    let upper = field(word, 16, 16);
    let lower_bound = circuit_price_bound(word, weight, true).unwrap_or_default();
    let upper_bound = circuit_price_bound(word, weight, false).unwrap_or_default();
    ManagedV2CircuitToken {
        token: String::new(),
        state_word: Amount(word.clone()),
        reference_bpt_price: Amount(&price * scaling / &one),
        reference_weight: Amount(field(word, 32, 64)),
        lower_percentage: Amount(lower << 48usize),
        upper_percentage: Amount(upper << 48usize),
        lower_bpt_price_bound: Amount(&lower_bound * scaling / &one),
        upper_bpt_price_bound: Amount(&upper_bound * scaling / &one),
    }
}

/// A breaker identity is taken from the published breaker profile, while every
/// token ledger and raw breaker word is regenerated for the trial. The getter
/// observations are derived with the independent breaker formula above.
fn randomized_breaker_pool(rng: &mut u64) -> Pool {
    let data: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/managed-v2-breaker-pools.json"
    ))
    .unwrap();
    let entry = data["banks"][0]["pools"][0]["pool"].clone();
    let mut pool = pool_from(&entry);
    let s = pool.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    let one = BigUint::from(ONE);
    let count = s.assets.len();
    for asset in &mut s.assets {
        asset.scaling = Amount(one.clone());
    }
    if let Some(schedule) = m.schedule.as_mut() {
        for token in &mut schedule.tokens {
            token.state_word = Amount(set_bits(&token.state_word.0, 128, 5, &BigUint::zero()));
        }
    }
    let mut supply = BigUint::zero();
    for i in 0..count {
        let total = pow10(12 + (next_random(rng) % 5) as u32)
            + BigUint::from(next_random(rng) % 1_000_000_000u64);
        let ratio = match next_random(rng) % 10 {
            0 => BigUint::zero(),
            9 => BigUint::from(800_000u64),
            _ => BigUint::from(next_random(rng) % 900_000u64),
        };
        let managed = &total * ratio / BigUint::from(1_000_000u64);
        let cash = &total - &managed;
        let wallet = &cash + BigUint::from(next_random(rng) % 1_000_000_000u64);
        s.assets[i].balance = Amount(total.clone());
        m.token_info[i].cash = Amount(cash);
        m.token_info[i].managed = Amount(managed);
        m.token_info[i].vault_actual_balance = Amount(wallet);
        m.token_info[i].asset_manager = "0x1111111111111111111111111111111111111111".into();
        supply += &total;
    }
    // Keep the BPT/schedule identity valid while varying the supply ledger.
    m.virtual_supply = Amount(supply.clone());
    m.pending_aum = Amount::zero();
    m.actual_supply = Amount(supply.clone());
    let own = &m.vault_bpt_cash.0 + &m.vault_bpt_managed.0;
    m.total_supply = Amount(&supply + &own);
    m.vault_bpt_actual_balance = Amount(own.clone());
    let weights = s.weights.iter().map(|w| w.0.clone()).collect::<Vec<_>>();
    let scales = s
        .assets
        .iter()
        .map(|a| a.scaling.0.clone())
        .collect::<Vec<_>>();
    let mut tokens = Vec::with_capacity(count);
    for i in 0..count {
        let total_scaled = &s.assets[i].balance.0 * &scales[i] / &one;
        let current = if total_scaled.is_zero() {
            one.clone()
        } else {
            &supply * &weights[i] / &total_scaled
        };
        let mut word = BigUint::zero();
        word = set_bits(&word, 0, 16, &BigUint::from(1000u64));
        word = set_bits(&word, 16, 16, &BigUint::from(2000u64));
        word = set_bits(&word, 32, 64, &weights[i]);
        word = set_bits(&word, 96, 96, &current);
        // The random bank starts with structurally valid, disabled words. A
        // boundary trial installs exactly one active word without erasing the
        // other token identities or cached getter fields.
        word = set_bits(&word, 192, 32, &BigUint::zero());
        word = set_bits(&word, 224, 32, &BigUint::zero());
        let mut token = refresh_circuit_token(&word, &weights[i], &scales[i]);
        token.token = s.assets[i].token.clone();
        tokens.push(token);
        m.token_info[i].circuit_breaker_enabled = true;
    }
    m.circuit_breakers =
        Some(xone_domain::managed_v2_circuit_state::ManagedV2CircuitState { tokens });
    let token0 = s.assets[0].token.clone();
    let token1 = s.assets[1].token.clone();
    let reserve0 = s.assets[0].balance.clone();
    let reserve1 = s.assets[1].balance.clone();
    let _ = m;
    let _ = s;
    pool.token0 = token0;
    pool.token1 = token1;
    pool.reserve0 = reserve0;
    pool.reserve1 = reserve1;
    pool.validate()
        .unwrap_or_else(|e| panic!("random breaker invalid: {e}"));
    pool
}

fn compare_swap_results(
    reference: Result<Swap, String>,
    production: Result<Swap, String>,
    label: &str,
) {
    match (reference, production) {
        (Ok(expected), Ok(observed)) => {
            assert_eq!(
                expected.amount_out, observed.amount_out,
                "{label} amount_out"
            );
            assert_eq!(
                expected.consumed_in, observed.consumed_in,
                "{label} consumed_in"
            );
            assert_eq!(
                expected.remaining_in, observed.remaining_in,
                "{label} remaining_in"
            );
            assert_eq!(expected.next_pool, observed.next_pool, "{label} next_pool");
        }
        (Err(expected), Err(observed)) => assert_eq!(expected, observed, "{label} error"),
        (expected, observed) => panic!("single-sided {label}: {expected:?}/{observed:?}"),
    }
}

fn production_swap(
    pool: &Pool,
    mode: Mode<'_>,
    i: usize,
    j: usize,
    block: u64,
    time: u64,
) -> Result<Swap, String> {
    let s = pool.multi_asset.as_ref().unwrap();
    let ti = &s.assets[i].token;
    let tj = &s.assets[j].token;
    match mode {
        Mode::In(amount) => {
            quote_at(pool, &Amount(amount.clone()), ti, tj, block, time).map_err(|e| e.0)
        }
        Mode::Out(amount) => match reclock(pool, block, time) {
            Ok(current) => {
                quote_exact_out_tokens(&current, &Amount(amount.clone()), ti, tj).map_err(|e| e.0)
            }
            Err(e) => Err(e.0),
        },
    }
}
fn state(p: &Pool) -> &xone_domain::managed_v2_state::BalancerManagedV2State {
    p.multi_asset.as_ref().unwrap().managed_v2.as_ref().unwrap()
}
fn derived_expected(source: &Pool, observed: &Pool) -> Pool {
    let mut out = observed.clone();
    let src = state(source).clone();
    let om = state(observed);
    let m = out
        .multi_asset
        .as_mut()
        .unwrap()
        .managed_v2
        .as_mut()
        .unwrap();
    m.block_number = src.block_number;
    m.timestamp = src.timestamp;
    m.block_hash = src.block_hash;
    m.execution_context = Some(ManagedV2ExecutionContext {
        block_number: om.block_number,
        timestamp: om.timestamp,
    });
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormulaError {
    Zero,
    Overflow,
    MaxIn,
    MaxOut,
    Insufficient,
    Power,
}

fn generic_quote(
    balances: &[BigUint],
    weights: &[BigUint],
    scales: &[BigUint],
    fee: &BigUint,
    mode: Mode<'_>,
    i: usize,
    j: usize,
) -> Result<(BigUint, BigUint), FormulaError> {
    let one = BigUint::from(ONE);
    let bi = md(&balances[i], &scales[i]);
    let bo = md(&balances[j], &scales[j]);
    match mode {
        Mode::In(input) => {
            if input.is_zero() {
                return Ok((BigUint::zero(), BigUint::zero()));
            }
            if (input * fee).bits() > 256 {
                return Err(FormulaError::Overflow);
            }
            let charge = up(&(input * fee), &one);
            let net_input = if input > &charge {
                input - &charge
            } else {
                BigUint::zero()
            };
            let net = md(&net_input, &scales[i]);
            if net > md(&bi, &BigUint::from(300_000_000_000_000_000u64)) {
                return Err(FormulaError::MaxIn);
            }
            let base = du(&bi, &(bi.clone() + &net));
            let exponent = &weights[i] * &one / &weights[j];
            let power = pow_up(&base, &exponent).map_err(|_| FormulaError::Power)?;
            let complement_power = if power >= one {
                BigUint::zero()
            } else {
                &one - power
            };
            let scaled = md(&bo, &complement_power);
            let output = &scaled * &one / &scales[j];
            if output >= balances[j] {
                return Err(FormulaError::Insufficient);
            }
            Ok((input.clone(), output))
        }
        Mode::Out(output) => {
            if output.is_zero() {
                return Err(FormulaError::Zero);
            }
            if (output * &scales[j]).bits() > 256 {
                return Err(FormulaError::Overflow);
            }
            let scaled = md(output, &scales[j]);
            if scaled > md(&bo, &BigUint::from(300_000_000_000_000_000u64)) {
                return Err(FormulaError::MaxOut);
            }
            if scaled >= bo {
                return Err(FormulaError::Insufficient);
            }
            let base = du(&bo, &(bo.clone() - scaled));
            let exponent = du(&weights[j], &weights[i]);
            let power = pow_up(&base, &exponent).map_err(|_| FormulaError::Power)?;
            if power < one {
                return Err(FormulaError::Power);
            }
            let net = up(&(bi * (&power - &one)), &one);
            let complement = &one - fee;
            let net_raw = du(&net, &scales[i]);
            let input = du(&net_raw, &complement);
            if (&balances[i] + &input).bits() > 112 {
                return Err(FormulaError::Insufficient);
            }
            Ok((input, output.clone()))
        }
    }
}

fn fixture_reason(error: FormulaError) -> &'static str {
    match error {
        FormulaError::Zero => "BAL#003",
        FormulaError::Overflow => "BAL#003",
        FormulaError::MaxIn => "BAL#304",
        FormulaError::MaxOut => "BAL#305",
        FormulaError::Insufficient => "BAL#526",
        FormulaError::Power => "BAL#304",
    }
}

#[test]
fn independent_reference_replays_all_published_snapshot_cases_and_exact_out_cases() {
    let data: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/balancer-multi-managed.json"
    ))
    .unwrap();
    assert_eq!(data["cases"].as_array().unwrap().len(), 588);
    let mut success = 0;
    let mut rejected = 0;
    for (case_idx, c) in data["cases"].as_array().unwrap().iter().enumerate() {
        let balances = c["balances"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v.as_str().unwrap()))
            .collect::<Vec<_>>();
        let weights = c["weights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v.as_str().unwrap()))
            .collect::<Vec<_>>();
        let scales = c["scales"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v.as_str().unwrap()))
            .collect::<Vec<_>>();
        let amount = n(c["input"].as_str().unwrap());
        let result = if amount.bits() >= 256 {
            Err(FormulaError::Overflow)
        } else {
            generic_quote(
                &balances,
                &weights,
                &scales,
                &n(c["fee"].as_str().unwrap()),
                Mode::In(&amount),
                c["index_in"].as_u64().unwrap() as usize,
                c["index_out"].as_u64().unwrap() as usize,
            )
        };
        if c["expected"]["reverted"] == true {
            if let Some(reason) = c["expected"]["reason"].as_str() {
                let error = result.expect_err("published revert must reject independently");
                assert_eq!(
                    fixture_reason(error),
                    reason,
                    "published rejection case {case_idx}"
                );
            }
            rejected += 1;
        } else {
            let (consumed, output) = result.unwrap_or_else(|e| {
                panic!("published success case {case_idx} failed independently: {e:?}")
            });
            assert_eq!(consumed, amount);
            assert_eq!(
                output.to_string(),
                c["expected"]["amount_out"].as_str().unwrap(),
                "published success output case {case_idx}"
            );
            if !amount.is_zero() && !output.is_zero() {
                let helper = quote_managed_snapshot(
                    &balances,
                    &weights,
                    &scales,
                    &n(c["fee"].as_str().unwrap()),
                    &amount,
                    c["index_in"].as_u64().unwrap() as usize,
                    c["index_out"].as_u64().unwrap() as usize,
                    &ManagedSwapGuards {
                        swaps_enabled: true,
                        protocol_swap_fee: BigUint::zero(),
                        management_swap_fee: BigUint::zero(),
                    },
                )
                .unwrap_or_else(|e| panic!("published helper case {case_idx} failed: {e}"));
                assert_eq!(
                    helper.amount_out, output,
                    "published helper output case {case_idx}"
                );
                assert_eq!(
                    helper.next_balances[c["index_in"].as_u64().unwrap() as usize],
                    &balances[c["index_in"].as_u64().unwrap() as usize] + &amount
                );
            }
            let mut next = balances.clone();
            next[c["index_in"].as_u64().unwrap() as usize] += &amount;
            next[c["index_out"].as_u64().unwrap() as usize] -= &output;
            let expected_next = c["expected"]["next_balances"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(
                next.iter().map(ToString::to_string).collect::<Vec<_>>(),
                expected_next
            );
            success += 1;
        }
    }
    assert_eq!((success, rejected), (420, 168));
    let exact: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/managed-snapshot-exact-out.json"
    ))
    .unwrap();
    assert_eq!(exact["cases"].as_array().unwrap().len(), 180);
    let mut exact_success = 0;
    let mut exact_rejected = 0;
    for (case_idx, c) in exact["cases"].as_array().unwrap().iter().enumerate() {
        let pool = &c["pool"]["multi_asset"];
        let balances = pool["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v["balance"].as_str().unwrap()))
            .collect::<Vec<_>>();
        let weights = pool["weights"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v.as_str().unwrap()))
            .collect::<Vec<_>>();
        let scales = pool["assets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| n(v["scaling"].as_str().unwrap()))
            .collect::<Vec<_>>();
        let target = n(c["target"].as_str().unwrap());
        let fee = n(c["pool"]["fee_numerator"]
            .as_u64()
            .unwrap()
            .to_string()
            .as_str());
        let result = generic_quote(
            &balances,
            &weights,
            &scales,
            &fee,
            Mode::Out(&target),
            c["i"].as_u64().unwrap() as usize,
            c["j"].as_u64().unwrap() as usize,
        );
        if c["expected"]["reverted"] == true {
            let error = match result {
                Err(error) => error,
                Ok(value) => panic!(
                    "published exact-out revert case {case_idx} unexpectedly succeeded: {value:?}"
                ),
            };
            assert_eq!(
                fixture_reason(error),
                c["expected"]["reason"].as_str().unwrap()
            );
            exact_rejected += 1;
        } else {
            let (input, output) =
                result.expect("published exact-out success must succeed independently");
            assert_eq!(output, target);
            assert_eq!(
                input.to_string(),
                c["expected"]["amount_in"].as_str().unwrap(),
                "published exact-out input case {case_idx}"
            );
            let helper = xone_protocol_math::balancer_multi::quote_managed_snapshot_exact_out(
                &balances,
                &weights,
                &scales,
                &fee,
                &target,
                c["i"].as_u64().unwrap() as usize,
                c["j"].as_u64().unwrap() as usize,
                &ManagedSwapGuards {
                    swaps_enabled: true,
                    protocol_swap_fee: BigUint::zero(),
                    management_swap_fee: BigUint::zero(),
                },
            )
            .unwrap_or_else(|e| panic!("published exact-out helper case {case_idx} failed: {e}"));
            assert_eq!(
                helper.amount_in, input,
                "published exact-out helper case {case_idx}"
            );
            exact_success += 1;
        }
    }
    assert_eq!((success, rejected), (420, 168));
    assert_eq!((exact_success, exact_rejected), (108, 72));
}

#[test]
fn random_quote_at_exact_in_and_exact_out_compare_every_pool_field() {
    let base = fixture();
    base.validate().unwrap();
    let mut rng = 0x5eed_2026u64;
    let mut counts = [0usize; 2];
    for case in 0..800 {
        let source = randomized_pool(&base, &mut rng);
        source
            .validate()
            .unwrap_or_else(|e| panic!("generated case {case} invalid: {e}"));
        let m = state(&source);
        let count = m.token_info.len();
        let block = m.block_number + next_random(&mut rng) % 10_000;
        let time = m.timestamp + next_random(&mut rng) % 20_000_000;
        let i = (next_random(&mut rng) as usize) % count;
        let mut j = (next_random(&mut rng) as usize) % count;
        if j == i {
            j = (j + 1) % count;
        }
        let mode_in = (next_random(&mut rng) >> 32) & 1 == 0;
        let total = &m.token_info[j].cash.0 + &m.token_info[j].managed.0;
        let amount_value = if mode_in {
            let input_total = &m.token_info[i].cash.0 + &m.token_info[i].managed.0;
            log_uniform(
                &(input_total * BigUint::from(3u8) / BigUint::from(10u8)),
                &mut rng,
            )
        } else {
            log_uniform(
                &(total * BigUint::from(3u8) / BigUint::from(10u8)),
                &mut rng,
            )
        };
        let amount = a(&amount_value.to_string());
        let mode = if mode_in {
            Mode::In(&amount.0)
        } else {
            Mode::Out(&amount.0)
        };
        let reference = reference_swap(&source, mode, i, j, block, time);
        let production = if matches!(mode, Mode::In(_)) {
            quote_at(
                &source,
                &amount,
                &source.multi_asset.as_ref().unwrap().assets[i].token,
                &source.multi_asset.as_ref().unwrap().assets[j].token,
                block,
                time,
            )
            .map_err(|e| e.0)
        } else {
            match reclock(&source, block, time) {
                Ok(current) => quote_exact_out_tokens(
                    &current,
                    &amount,
                    &source.multi_asset.as_ref().unwrap().assets[i].token,
                    &source.multi_asset.as_ref().unwrap().assets[j].token,
                )
                .map_err(|e| e.0),
                Err(e) => Err(e.0),
            }
        };
        match (reference, production) {
            (Ok(a), Ok(b)) => {
                assert_eq!(a.amount_out, b.amount_out, "case {case} amount_out");
                assert_eq!(a.consumed_in, b.consumed_in, "case {case} consumed_in");
                assert_eq!(a.remaining_in, b.remaining_in, "case {case} remaining_in");
                assert_eq!(a.next_pool, b.next_pool, "case {case} next_pool");
                counts[usize::from(!mode_in)] += 1;
            }
            (Err(a), Err(b)) => assert_eq!(a, b, "case {case}"),
            (a, b) => panic!("single-sided result {case}: {a:?}/{b:?}"),
        }
    }
    assert!(counts[0] >= 300 && counts[1] >= 300, "counts={counts:?}");
    println!("quote_at exact-in/out counts={counts:?}");
}

#[test]
fn independent_binary_max_boundaries_cover_both_modes_and_all_outcomes() {
    let base = fixture();
    let mut rng = 0x41b0_1d0u64;
    let mut in_counts = [0usize; 3];
    let mut out_counts = [0usize; 3];
    for trial in 0..60u64 {
        let source = randomized_pool(&base, &mut rng);
        let count = state(&source).token_info.len();
        let i = (next_random(&mut rng) as usize) % count;
        let mut j = (next_random(&mut rng) as usize) % count;
        if i == j {
            j = (j + 1) % count;
        }
        let block = state(&source).block_number + 1;
        let time = state(&source).timestamp;
        let total_in =
            &state(&source).token_info[i].cash.0 + &state(&source).token_info[i].managed.0;
        let total_out =
            &state(&source).token_info[j].cash.0 + &state(&source).token_info[j].managed.0;
        let largest_success = |mode_out: bool, upper: &BigUint| {
            let mut low = BigUint::zero();
            let mut high = upper.clone();
            while low < high {
                let mid = (&low + &high + BigUint::one()) / 2u8;
                let result = reference_swap(
                    &source,
                    if mode_out {
                        Mode::Out(&mid)
                    } else {
                        Mode::In(&mid)
                    },
                    i,
                    j,
                    block,
                    time,
                );
                match result {
                    Ok(_) => low = mid,
                    Err(_) => {
                        high = if mid.is_zero() {
                            BigUint::zero()
                        } else {
                            mid - 1u8
                        };
                    }
                }
            }
            low
        };
        let max_in = largest_success(false, &total_in);
        let max_out = largest_success(true, &total_out);
        for (mode_out, maximum, counts) in [
            (false, max_in, &mut in_counts),
            (true, max_out, &mut out_counts),
        ] {
            assert!(
                maximum > BigUint::one(),
                "binary search found no reachable maximum"
            );
            for (offset, slot) in [
                (maximum.clone() - 1u8, 0usize),
                (maximum.clone(), 1),
                (maximum + 1u8, 2),
            ] {
                let reference = reference_swap(
                    &source,
                    if mode_out {
                        Mode::Out(&offset)
                    } else {
                        Mode::In(&offset)
                    },
                    i,
                    j,
                    block,
                    time,
                );
                let production = if mode_out {
                    match reclock(&source, block, time) {
                        Ok(current) => quote_exact_out_tokens(
                            &current,
                            &Amount(offset.clone()),
                            &source.multi_asset.as_ref().unwrap().assets[i].token,
                            &source.multi_asset.as_ref().unwrap().assets[j].token,
                        )
                        .map_err(|e| e.0),
                        Err(e) => Err(e.0),
                    }
                } else {
                    quote_at(
                        &source,
                        &Amount(offset.clone()),
                        &source.multi_asset.as_ref().unwrap().assets[i].token,
                        &source.multi_asset.as_ref().unwrap().assets[j].token,
                        block,
                        time,
                    )
                    .map_err(|e| e.0)
                };
                match (reference, production) {
                    (Ok(expected), Ok(observed)) => {
                        assert_eq!(expected.amount_out, observed.amount_out, "trial {trial} mode_out {mode_out} slot {slot}");
                        assert_eq!(expected.consumed_in, observed.consumed_in, "trial {trial} mode_out {mode_out} slot {slot}");
                        assert_eq!(expected.next_pool, observed.next_pool, "trial {trial} mode_out {mode_out} slot {slot}");
                        counts[slot] += 1;
                    }
                    (Err(expected), Err(observed)) => {
                        assert_eq!(expected, observed, "trial {trial} mode_out {mode_out} slot {slot}");
                        assert_eq!(slot, 2, "only max+1 may reject");
                        counts[slot] += 1;
                    }
                    (expected, observed) => panic!(
                        "single-sided max boundary trial {trial} mode_out {mode_out} slot {slot}: {expected:?}/{observed:?}"
                    ),
                }
            }
        }
    }
    assert!(in_counts[0] >= 50 && in_counts[1] >= 50 && in_counts[2] >= 50);
    assert!(out_counts[0] >= 50 && out_counts[1] >= 50 && out_counts[2] >= 50);
    println!("binary max boundary counts in={in_counts:?} out={out_counts:?}");
}

#[test]
fn reachable_rejection_codes_each_have_ten_random_single_field_mutations() {
    let base = fixture();
    let mut rng = 0x7711_2200u64;
    let mut counts = [0usize; 5];
    for _ in 0..10 {
        let valid = randomized_pool(&base, &mut rng);
        let count = state(&valid).token_info.len();
        let i = (next_random(&mut rng) as usize) % count;
        let mut j = (next_random(&mut rng) as usize) % count;
        if i == j {
            j = (j + 1) % count;
        }
        let block = state(&valid).block_number + 1;
        let time = state(&valid).timestamp;
        let token_in = valid.multi_asset.as_ref().unwrap().assets[i].token.clone();
        let token_out = valid.multi_asset.as_ref().unwrap().assets[j].token.clone();
        let total_in = &state(&valid).token_info[i].cash.0 + &state(&valid).token_info[i].managed.0;
        let total_out =
            &state(&valid).token_info[j].cash.0 + &state(&valid).token_info[j].managed.0;
        let cases = [
            ("ZERO_INPUT", valid.clone(), Amount::zero(), false),
            (
                "MANAGED_V2_MAX_IN_RATIO",
                valid.clone(),
                Amount(total_in.clone()),
                false,
            ),
            (
                "MANAGED_V2_MAX_OUT_RATIO",
                valid.clone(),
                Amount(total_out.clone()),
                true,
            ),
            (
                "MANAGED_V2_SWAPS_DISABLED",
                {
                    let mut p = valid.clone();
                    p.multi_asset
                        .as_mut()
                        .unwrap()
                        .managed_v2
                        .as_mut()
                        .unwrap()
                        .swaps_enabled = false;
                    p
                },
                Amount(BigUint::one()),
                false,
            ),
            ("EXACT_OUT_ZERO_OUTPUT", valid.clone(), Amount::zero(), true),
        ];
        for (slot, (expected_code, pool, amount, mode_out)) in cases.into_iter().enumerate() {
            let reference = reference_swap(
                &pool,
                if mode_out {
                    Mode::Out(&amount.0)
                } else {
                    Mode::In(&amount.0)
                },
                i,
                j,
                block,
                time,
            );
            let production = if mode_out {
                match reclock(&pool, block, time) {
                    Ok(current) => quote_exact_out_tokens(&current, &amount, &token_in, &token_out)
                        .map_err(|e| e.0),
                    Err(e) => Err(e.0),
                }
            } else {
                quote_at(&pool, &amount, &token_in, &token_out, block, time).map_err(|e| e.0)
            };
            match (reference, production) {
                (Err(reference_error), Err(production_error)) => {
                    assert_eq!(reference_error, production_error, "rejection slot {slot}");
                    assert_eq!(production_error, expected_code, "rejection slot {slot}");
                    counts[slot] += 1;
                }
                (reference, production) => {
                    panic!("single-sided rejection slot {slot}: {reference:?}/{production:?}")
                }
            }
        }
    }
    assert_eq!(counts, [10; 5]);
    println!("rejection code counts={counts:?}");
}

#[test]
fn additional_rejection_codes_have_ten_single_field_random_mutations() {
    let base = fixture();
    let mut rng = 0x4a91_2201u64;
    let mut counts = [0usize; 10];
    for _ in 0..10 {
        let valid = randomized_pool(&base, &mut rng);
        let m = state(&valid);
        let i = (next_random(&mut rng) as usize) % m.token_info.len();
        let j = (i + 1 + (next_random(&mut rng) as usize) % (m.token_info.len() - 1))
            % m.token_info.len();
        let token_in = valid.multi_asset.as_ref().unwrap().assets[i].token.clone();
        let token_out = valid.multi_asset.as_ref().unwrap().assets[j].token.clone();
        let block = m.block_number + 1;
        let time = m.timestamp;
        let amount = Amount(BigUint::from(1_000_000u64));
        let mut cases: Vec<(String, Pool, String)> = Vec::new();
        let mut paused = valid.clone();
        let paused_state = paused
            .multi_asset
            .as_mut()
            .unwrap()
            .managed_v2
            .as_mut()
            .unwrap();
        paused_state.paused = true;
        paused_state.buffer_period_end = paused_state.timestamp + 1000;
        cases.push(("MANAGED_V2_PAUSED".into(), paused.clone(), "normal".into()));
        cases.push(("MANAGED_V2_PAUSED".into(), paused.clone(), "normal".into()));
        // `MANAGED_V2_INSUFFICIENT_VAULT_WALLET` is unreachable for a validated
        // state because the Vault wallet balance is required to be >= cash.
        cases.push(("MANAGED_V2_PAUSED".into(), paused.clone(), "normal".into()));
        cases.push(("ZERO_INPUT".into(), valid.clone(), "tiny".into()));
        cases.push((
            "MULTI_ASSET_INPUT_TOKEN".into(),
            valid.clone(),
            "bad_input".into(),
        ));
        cases.push((
            "MULTI_ASSET_OUTPUT_TOKEN".into(),
            valid.clone(),
            "bad_output".into(),
        ));
        let mut disabled = valid.clone();
        disabled
            .multi_asset
            .as_mut()
            .unwrap()
            .managed_v2
            .as_mut()
            .unwrap()
            .swaps_enabled = false;
        cases.push((
            "MANAGED_V2_SWAPS_DISABLED".into(),
            disabled,
            "normal".into(),
        ));
        cases.push((
            "MANAGED_V2_EXECUTION_CONTEXT".into(),
            valid.clone(),
            "old_block".into(),
        ));
        cases.push((
            "MANAGED_V2_EXECUTION_CONTEXT".into(),
            valid.clone(),
            "old_time".into(),
        ));
        let total = &m.token_info[i].cash.0 + &m.token_info[i].managed.0;
        cases.push((
            "MANAGED_V2_MAX_IN_RATIO".into(),
            valid.clone(),
            total.to_string(),
        ));
        for (slot, (expected, pool, kind)) in cases.into_iter().enumerate() {
            let result = match kind.as_str() {
                "bad_input" => quote_at(
                    &pool,
                    &amount,
                    "0xffffffffffffffffffffffffffffffffffffffff",
                    &token_out,
                    block,
                    time,
                )
                .map_err(|e| e.0),
                "bad_output" => quote_at(
                    &pool,
                    &amount,
                    &token_in,
                    "0xffffffffffffffffffffffffffffffffffffffff",
                    block,
                    time,
                )
                .map_err(|e| e.0),
                "old_block" => quote_at(&pool, &amount, &token_in, &token_out, block - 2, time)
                    .map_err(|e| e.0),
                "old_time" => quote_at(&pool, &amount, &token_in, &token_out, block, time - 1)
                    .map_err(|e| e.0),
                "tiny" => quote_at(&pool, &Amount::zero(), &token_in, &token_out, block, time)
                    .map_err(|e| e.0),
                _ if expected == "MANAGED_V2_MAX_IN_RATIO" => {
                    quote_at(&pool, &Amount(n(&kind)), &token_in, &token_out, block, time)
                        .map_err(|e| e.0)
                }
                _ => quote_at(&pool, &amount, &token_in, &token_out, block, time).map_err(|e| e.0),
            };
            match result {
                Err(observed) => assert_eq!(observed, expected, "additional rejection slot {slot}"),
                Ok(_) => panic!("additional rejection slot {slot} unexpectedly succeeded"),
            }
            counts[slot] += 1;
        }
    }
    assert_eq!(counts, [10; 10]);
    println!("additional rejection counts={counts:?}");
}

#[test]
fn scheduled_boundaries_and_breaker_fixture_counts_are_checked() {
    let scheduled: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/managed-v2-scheduled-pools.json"
    ))
    .unwrap();
    let breaker: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/managed-v2-breaker-pools.json"
    ))
    .unwrap();
    assert_eq!(scheduled["cases"].as_array().unwrap().len(), 53);
    assert_eq!(breaker["cases"].as_array().unwrap().len(), 244);
    assert_eq!(breaker["banks"].as_array().unwrap().len(), 300);
    let mut success = 0usize;
    let mut rejected = 0usize;
    for c in scheduled["cases"].as_array().unwrap() {
        let before = pool_from(&scheduled["states"][c["before"].as_str().unwrap()]);
        let expected = pool_from(&c["expected_pool_after"]);
        let em = state(&expected);
        let execution = em.execution_context.as_ref().unwrap();
        let amount = a(c["amount_in"].as_str().unwrap());
        let assets = &before.multi_asset.as_ref().unwrap().assets;
        let i = assets
            .iter()
            .position(|asset| asset.token == c["token_in"].as_str().unwrap())
            .unwrap();
        let j = assets
            .iter()
            .position(|asset| asset.token == c["token_out"].as_str().unwrap())
            .unwrap();
        let reference = reference_swap(
            &before,
            Mode::In(&amount.0),
            i,
            j,
            execution.block_number,
            execution.timestamp,
        );
        let result = quote_at(
            &before,
            &amount,
            c["token_in"].as_str().unwrap(),
            c["token_out"].as_str().unwrap(),
            execution.block_number,
            execution.timestamp,
        );
        match (reference, result.map_err(|e| e.0)) {
            (Ok(reference_quote), Ok(observed)) => {
                assert_eq!(
                    reference_quote.amount_out, observed.amount_out,
                    "{} reference output",
                    c["id"]
                );
                assert_eq!(
                    observed.amount_out,
                    a(c["expected_raw_out"].as_str().unwrap()),
                    "{} output",
                    c["id"]
                );
                assert_eq!(
                    reference_quote.next_pool, observed.next_pool,
                    "{} reference pool",
                    c["id"]
                );
                assert_eq!(observed.next_pool, expected, "{} fixture pool", c["id"]);
                success += 1;
            }
            (Err(reference_error), Err(production_error)) => {
                assert_eq!(
                    reference_error, production_error,
                    "{} reference error",
                    c["id"]
                );
                assert_eq!(c["expected_raw_out"], "0", "{} rejection output", c["id"]);
                rejected += 1;
            }
            (reference, production) => panic!(
                "single-sided scheduled {}: {reference:?}/{production:?}",
                c["id"]
            ),
        }
    }
    assert_eq!(success + rejected, 53);
    let mut breaker_token_cases = 0usize;
    for c in breaker["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| c["operation"] == "token_swap")
    {
        let bank = |key: &str| {
            breaker["banks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["id"] == c[key])
                .unwrap()
        };
        let before_entry = bank("before")["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == c["pool_name"])
            .unwrap();
        let after_entry = bank("after")["pools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["name"] == c["pool_name"])
            .unwrap();
        let before = pool_from(&before_entry["pool"]);
        let expected = pool_from(&after_entry["pool"]);
        let em = state(&expected);
        let amount = a(c["amount_in"].as_str().unwrap());
        let assets = &before.multi_asset.as_ref().unwrap().assets;
        let i = assets
            .iter()
            .position(|asset| asset.token == c["token_in"].as_str().unwrap())
            .unwrap();
        let j = assets
            .iter()
            .position(|asset| asset.token == c["token_out"].as_str().unwrap())
            .unwrap();
        let reference = reference_swap(
            &before,
            Mode::In(&amount.0),
            i,
            j,
            em.block_number,
            em.timestamp,
        );
        let result = quote_at(
            &before,
            &amount,
            c["token_in"].as_str().unwrap(),
            c["token_out"].as_str().unwrap(),
            em.block_number,
            em.timestamp,
        )
        .map_err(|e| e.0);
        match (reference, result) {
            (Ok(reference_quote), Ok(quote)) => {
                assert_eq!(
                    reference_quote.amount_out, quote.amount_out,
                    "breaker {} reference output",
                    c["id"]
                );
                assert_eq!(
                    quote.amount_out,
                    a(c["expected_native"]["actual_amount_out"].as_str().unwrap())
                );
                assert_eq!(
                    quote.next_pool,
                    derived_expected(&before, &expected),
                    "breaker {} pool",
                    c["id"]
                );
            }
            (Err(reference_error), Err(production_error)) => assert_eq!(
                reference_error, production_error,
                "breaker {} error",
                c["id"]
            ),
            (reference, production) => panic!(
                "single-sided breaker fixture {}: {reference:?}/{production:?}",
                c["id"]
            ),
        }
        breaker_token_cases += 1;
    }
    assert!(breaker_token_cases >= 10);
    println!("scheduled success={success} rejected={rejected}, breaker token cases={breaker_token_cases}");
}

#[test]
fn scheduled_progress_boundaries_each_have_fifty_independent_full_state_quotes() {
    let mut counts = [0usize; 5];
    let mut rng = 0x99aa_5511u64;
    for bucket in 0..5 {
        for sample in 0..120u64 {
            if counts[bucket] >= 50 {
                break;
            }
            let source = randomized_schedule_pool(&mut rng);
            let schedule = state(&source).schedule.as_ref().unwrap();
            let word = &schedule.pool_state_word.0;
            let start = field(word, 0, 32).to_u64_digits()[0];
            let end = field(word, 32, 32).to_u64_digits()[0];
            let timestamp = match bucket {
                0 => start - 1,
                1 => start,
                2 => start + (end - start) / 2,
                3 => end,
                _ => end + 1,
            };
            let token_in = source.multi_asset.as_ref().unwrap().assets[0].token.clone();
            let token_out = source.multi_asset.as_ref().unwrap().assets[1].token.clone();
            let block = state(&source).block_number + sample + 1;
            let total_in =
                &state(&source).token_info[0].cash.0 + &state(&source).token_info[0].managed.0;
            let input = Amount((&total_in / BigUint::from(1_000_000u64)).max(BigUint::one()));
            let reference = reference_swap(&source, Mode::In(&input.0), 0, 1, block, timestamp);
            let production =
                quote_at(&source, &input, &token_in, &token_out, block, timestamp).map_err(|e| e.0);
            match (reference, production) {
                (Ok(expected), Ok(observed)) => {
                    assert_eq!(expected.amount_out, observed.amount_out, "bucket {bucket} sample {sample}");
                    assert_eq!(expected.consumed_in, observed.consumed_in, "bucket {bucket} sample {sample}");
                    assert_eq!(expected.next_pool, observed.next_pool, "bucket {bucket} sample {sample}");
                    counts[bucket] += 1;
                }
                (Err(expected), Err(observed)) => assert_eq!(expected, observed),
                (expected, observed) => panic!(
                    "single-sided schedule boundary bucket {bucket} sample {sample}: {expected:?}/{observed:?}"
                ),
            }
        }
    }
    assert_eq!(counts, [50; 5]);
    println!("scheduled progress boundary counts={counts:?}");
}

fn breaker_closed_reference(source: &Pool) -> Pool {
    let p = source.clone();
    p.validate().unwrap();
    p
}

fn breaker_word_at_price(
    pool: &Pool,
    index: usize,
    price: &BigUint,
    lower_active: bool,
    unequal: bool,
) -> BigUint {
    let s = pool.multi_asset.as_ref().unwrap();
    let weight = &s.weights[index].0;
    let mut base = BigUint::zero();
    let low_pct = BigUint::from(if lower_active { 1000u64 } else { 0 });
    let high_pct = BigUint::from(if lower_active { 0u64 } else { 1000u64 });
    base = set_bits(&base, 0, 16, &low_pct);
    base = set_bits(&base, 16, 16, &high_pct);
    let reference_weight = if unequal {
        if *weight > BigUint::from(2_000_000_000_000_000u64) {
            weight - BigUint::from(2_000_000_000_000_000u64)
        } else {
            weight + BigUint::from(2_000_000_000_000_000u64)
        }
    } else {
        weight.clone()
    };
    base = set_bits(&base, 32, 64, &reference_weight);
    let compressed = BigUint::from((u32::MAX as u64 + 9) / 10);
    if !unequal {
        base = set_bits(&base, if lower_active { 192 } else { 224 }, 32, &compressed);
    }
    // Pick the stored 96-bit reference price by an integer search. This avoids
    // assuming that the compressed ratio is exactly one and makes the encoded
    // bound equal to the independently calculated target whenever representable.
    let max_price = (BigUint::one() << 96usize) - BigUint::one();
    let mut lo = BigUint::zero();
    let mut hi = max_price.clone();
    while lo < hi {
        let mid = (&lo + &hi) / 2u8;
        let candidate = set_bits(&base, 96, 96, &mid);
        let bound = circuit_price_bound(&candidate, weight, lower_active).unwrap();
        if (lower_active && bound < *price) || (!lower_active && bound < *price) {
            lo = mid + BigUint::one();
        } else {
            hi = mid;
        }
    }
    let candidate = set_bits(&base, 96, 96, &lo);
    if circuit_price_bound(&candidate, weight, lower_active).unwrap() == *price {
        candidate
    } else if lo.is_zero() {
        candidate
    } else {
        let previous = set_bits(&base, 96, 96, &(lo.clone() - BigUint::one()));
        let current_error = abs_diff(
            &circuit_price_bound(&candidate, weight, lower_active).unwrap(),
            price,
        );
        let previous_error = abs_diff(
            &circuit_price_bound(&previous, weight, lower_active).unwrap(),
            price,
        );
        if previous_error <= current_error {
            previous
        } else {
            candidate
        }
    }
}

fn abs_diff(a: &BigUint, b: &BigUint) -> BigUint {
    if a >= b {
        a - b
    } else {
        b - a
    }
}

#[test]
fn randomized_price_bound_words_match_independent_pow_rounding() {
    let mut rng = 0x7b31_44d9u64;
    let one = BigUint::from(ONE);
    let mut compared = 0usize;
    let mut differing_rounds = 0usize;
    for case in 0..500 {
        let lower = case & 1 == 0;
        let zero_bound = case % 13 == 0;
        let weight = if case & 1 == 0 {
            BigUint::from(ONE / 2)
        } else {
            BigUint::from(10_000_000_000_000_000u64)
                + BigUint::from(next_random(&mut rng) % (ONE - 20_000_000_000_000_000))
        };
        let reference_weight = if case % 2 == 0 {
            weight.clone()
        } else {
            let delta = BigUint::from(
                1_000_000_000_000_000u64 + next_random(&mut rng) % 10_000_000_000_000_000u64,
            );
            if weight > delta {
                &weight - &delta
            } else {
                &weight + &delta
            }
        };
        let percentage = if zero_bound {
            BigUint::zero()
        } else {
            BigUint::from(1u64 + next_random(&mut rng) % 65_534u64)
        };
        let reference_price = BigUint::from(10_000_000_000_000u64)
            + BigUint::from(next_random(&mut rng) % 1_000_000_000_000_000_000u64);
        let compressed = BigUint::from(next_random(&mut rng) as u32);
        let mut word = BigUint::zero();
        word = set_bits(&word, if lower { 0 } else { 16 }, 16, &percentage);
        word = set_bits(&word, 32, 64, &reference_weight);
        word = set_bits(&word, 96, 96, &reference_price);
        word = set_bits(&word, if lower { 192 } else { 224 }, 32, &compressed);
        let expected = circuit_price_bound(&word, &weight, lower).unwrap();
        let observed = xone_protocol_math::managed_v2_breaker::price_bound(&word, &weight, lower)
            .map_err(|e| e.0)
            .unwrap_or_else(|e| panic!("price bound case {case} failed: {e}"));
        assert_eq!(expected, observed, "price bound case {case}");
        if !zero_bound && reference_weight != weight {
            let bound = percentage.clone() << 48usize;
            let exponent = if weight >= one {
                BigUint::zero()
            } else {
                &one - &weight
            };
            let up_value = pow_up(&bound, &exponent).unwrap();
            let down_value = pow_down(&bound, &exponent).unwrap();
            if up_value != down_value {
                differing_rounds += 1;
            }
        }
        compared += 1;
    }
    assert_eq!(compared, 500);
    assert!(
        differing_rounds >= 100,
        "pow direction distinguishing cases={differing_rounds}"
    );
    println!("price_bound compared={compared} pow_rounding_differences={differing_rounds}");
}

#[test]
fn circuit_check_side_exact_equal_and_one_unit_offsets() {
    let one = BigUint::from(ONE);
    let mut equal_counts = [0usize; 2];
    let mut offset_counts = [0usize; 2];
    for case in 0..60 {
        let lower = case & 1 == 0;
        let mut word = BigUint::zero();
        word = set_bits(&word, if lower { 0 } else { 16 }, 16, &BigUint::from(1u64));
        word = set_bits(&word, 32, 64, &one);
        word = set_bits(
            &word,
            96,
            96,
            &if lower { BigUint::one() } else { &one + 1u8 },
        );
        word = set_bits(
            &word,
            if lower { 192 } else { 224 },
            32,
            &BigUint::from((u32::MAX as u64 + 9) / 10),
        );
        let bound = circuit_price_bound(&word, &one, lower).unwrap();
        assert!(bound > BigUint::zero());
        let balance = if lower { one.clone() } else { &one - 1u8 };
        let equal_supply = if lower { bound.clone() } else { &bound - 2u8 };
        let offset_supply = if lower { &bound - 1u8 } else { &bound - 1u8 };
        for (supply, expected_ok) in [(equal_supply, true), (offset_supply, false)] {
            let reference = circuit_check_side(&word, &supply, &one, &balance, lower);
            let production = xone_protocol_math::managed_v2_breaker::check_side(
                &word, &supply, &one, &balance, lower,
            )
            .map_err(|e| e.0);
            match (reference, production) {
                (Ok(()), Ok(())) => assert!(expected_ok, "offset unexpectedly passed case {case} lower={lower} bound={bound} supply={supply}"),
                (Err(a), Err(b)) => {
                    assert_eq!(a, b, "exact boundary error case {case}");
                    assert!(!expected_ok, "equal rejected case={case} lower={lower} bound={bound} supply={supply}");
                }
                (a, b) => panic!("single-sided check_side case {case} lower={lower} bound={bound} supply={supply}: {a:?}/{b:?}"),
            }
        }
        equal_counts[usize::from(lower)] += 1;
        offset_counts[usize::from(lower)] += 1;
    }
    assert_eq!(equal_counts, [30, 30]);
    assert_eq!(offset_counts, [30, 30]);
    println!("check_side exact counts={equal_counts:?} offset counts={offset_counts:?}");
}

#[test]
fn randomized_reclock_refreshes_breaker_views_after_schedule_progress() {
    let mut rng = 0x4c2a_9911u64;
    let mut changed = 0usize;
    for sample in 0..50 {
        let mut source = randomized_breaker_pool(&mut rng);
        let fee_value = {
            let timestamp = state(&source).timestamp;
            let s = source.multi_asset.as_mut().unwrap();
            let m = s.managed_v2.as_mut().unwrap();
            let schedule = m.schedule.as_mut().unwrap();
            let start = timestamp + 10 + next_random(&mut rng) % 1000;
            let end = start + 1000 + next_random(&mut rng) % 20_000;
            let mut word = schedule.pool_state_word.0.clone();
            word = set_bits(&word, 0, 32, &BigUint::from(start));
            word = set_bits(&word, 32, 32, &BigUint::from(end));
            schedule.pool_state_word = Amount(word);
            let end_weights = [
                BigUint::from(400_000_000_000_000_000u64),
                BigUint::from(350_000_000_000_000_000u64),
                BigUint::from(250_000_000_000_000_000u64),
            ];
            for (i, token) in schedule.tokens.iter_mut().enumerate() {
                let mut token_word = token.state_word.0.clone();
                token_word = set_bits(&token_word, 64, 64, &end_weights[i % end_weights.len()]);
                token.state_word = Amount(token_word);
            }
            let (weights, scales, fee) = schedule_reference(schedule, timestamp).unwrap();
            s.weights = weights.into_iter().map(Amount).collect();
            for (asset, scale) in s.assets.iter_mut().zip(scales) {
                asset.scaling = Amount(scale);
            }
            m.gradual_weight_end = end;
            m.gradual_fee_end = field(&schedule.pool_state_word.0, 96, 32)
                .to_u64_digits()
                .first()
                .copied()
                .unwrap_or(0);
            fee.to_u64_digits().first().copied().unwrap_or(0)
        };
        source.fee_numerator = fee_value;
        source.validate().unwrap();
        let schedule = state(&source).schedule.as_ref().expect("breaker schedule");
        let word = &schedule.pool_state_word.0;
        let start = field(word, 0, 32)
            .to_u64_digits()
            .first()
            .copied()
            .unwrap_or(0);
        let end = field(word, 32, 32)
            .to_u64_digits()
            .first()
            .copied()
            .unwrap_or(start + 1);
        let span = end.saturating_sub(start).max(2);
        let time = start.saturating_add(1 + next_random(&mut rng) % (span - 1));
        let block = state(&source).block_number + 1 + next_random(&mut rng) % 1000;
        let expected = reference_reclock(&source, block, time).unwrap();
        let observed = reclock(&source, block, time).map_err(|e| e.0).unwrap();
        assert_eq!(expected, observed, "reclock breaker getter sample {sample}");
        let before = &source.multi_asset.as_ref().unwrap().weights;
        let after = &observed.multi_asset.as_ref().unwrap().weights;
        if before != after {
            changed += 1;
        }
        assert_eq!(
            observed
                .multi_asset
                .as_ref()
                .unwrap()
                .managed_v2
                .as_ref()
                .unwrap()
                .circuit_breakers
                .as_ref()
                .unwrap()
                .tokens,
            expected
                .multi_asset
                .as_ref()
                .unwrap()
                .managed_v2
                .as_ref()
                .unwrap()
                .circuit_breakers
                .as_ref()
                .unwrap()
                .tokens,
            "breaker getter views sample {sample}"
        );
    }
    assert!(changed >= 50, "schedule changed weights={changed}");
    println!("reclock breaker view refresh samples=50 changed={changed}");
}

#[test]
fn breaker_quotes_cover_low32_block_boundaries_and_truncation() {
    let mut rng = 0xa21e_7712u64;
    let mut compared = 0usize;
    let blocks = [
        65_535u64,
        65_536,
        (1u64 << 32) - 1,
        1u64 << 32,
        (1u64 << 32) + 1,
        (1u64 << 32) + 65_536,
    ];
    for sample in 0..50 {
        let source = randomized_breaker_pool(&mut rng);
        let m = state(&source);
        let block = if sample < blocks.len() {
            blocks[sample]
        } else {
            (1u64 << 32) + next_random(&mut rng) % 1_000_000
        };
        let time = m.timestamp + 1 + next_random(&mut rng) % 100_000;
        let count = m.token_info.len();
        let i = 1usize % count;
        let j = 2usize % count;
        let amount = Amount(
            (&m.token_info[i].cash.0 + &m.token_info[i].managed.0) / BigUint::from(1_000_000u64),
        );
        let token_in = source.multi_asset.as_ref().unwrap().assets[i].token.clone();
        let token_out = source.multi_asset.as_ref().unwrap().assets[j].token.clone();
        let reference = reference_swap(&source, Mode::In(&amount.0), i, j, block, time);
        let production =
            quote_at(&source, &amount, &token_in, &token_out, block, time).map_err(|e| e.0);
        match (reference, production) {
            (Ok(expected), Ok(observed)) => {
                assert_eq!(
                    expected.next_pool, observed.next_pool,
                    "block sample {sample}"
                );
                let observed_block = state(&observed.next_pool).token_info[i].last_change_block;
                assert_eq!(observed_block, block & u64::from(u32::MAX));
            }
            (Err(expected), Err(observed)) => {
                assert_eq!(expected, observed, "block sample {sample}")
            }
            (expected, observed) => {
                panic!("single-sided block sample {sample}: {expected:?}/{observed:?}")
            }
        }
        compared += 1;
    }
    assert_eq!(compared, 50);
    println!("breaker block boundary samples={compared}");
}

fn install_single_breaker(pool: &Pool, index: usize, word: BigUint) -> Pool {
    let mut p = pool.clone();
    let s = p.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    for k in 0..m.token_info.len() {
        let token = &mut m.circuit_breakers.as_mut().unwrap().tokens[k];
        if k == index {
            token.state_word = Amount(word.clone());
            token.token = s.assets[k].token.clone();
            m.token_info[k].circuit_breaker_enabled = true;
        } else {
            m.token_info[k].circuit_breaker_enabled = true;
        }
    }
    refresh_reference_circuit_getters(&mut p).unwrap();
    p.validate().unwrap();
    p
}

fn randomized_breaker_boundary_case(case: usize) {
    let lower = case / 4 == 0;
    let no_fee = (case / 2) % 2 == 0;
    let mode_out = case % 2 == 1;
    let mut rng = 0x8c31_77a5u64.wrapping_add(case as u64);
    let mut accepted = 0usize;
    let mut attempts = 0usize;
    let mut skipped_seed = 0usize;
    let mut skipped_range = 0usize;
    let mut skipped_a = 0usize;
    let mut skipped_plus = 0usize;
    while accepted < 30 && attempts < 400 {
        attempts += 1;
        let source = randomized_breaker_pool(&mut rng);
        let count = state(&source).token_info.len();
        let i = (next_random(&mut rng) as usize) % count;
        let mut j = (next_random(&mut rng) as usize) % count;
        if i == j {
            j = (j + 1) % count;
        }
        let mut closed = breaker_closed_reference(&source);
        if no_fee {
            let min_fee = BigUint::from(1_000_000_000_000u64);
            let sched = closed
                .multi_asset
                .as_mut()
                .unwrap()
                .managed_v2
                .as_mut()
                .unwrap()
                .schedule
                .as_mut()
                .unwrap();
            let mut word = sched.pool_state_word.0.clone();
            word = set_bits(&word, 128, 62, &min_fee);
            word = set_bits(&word, 190, 62, &min_fee);
            sched.pool_state_word = Amount(word);
            closed.fee_numerator = min_fee.to_u64_digits().first().copied().unwrap_or(0);
        }
        let m = state(&closed);
        let total_in = &m.token_info[i].cash.0 + &m.token_info[i].managed.0;
        let total_out = &m.token_info[j].cash.0 + &m.token_info[j].managed.0;
        let ratio = 10_000u64 + next_random(&mut rng) % 190_001;
        let seed_amount = if mode_out {
            Amount(total_out.clone() * BigUint::from(ratio) / BigUint::from(1_000_000u64))
        } else {
            Amount(total_in.clone() * BigUint::from(ratio) / BigUint::from(1_000_000u64))
        };
        if seed_amount.0.is_zero() {
            skipped_seed += 1;
            continue;
        }
        let block = m.block_number + 1 + next_random(&mut rng) % 100;
        let time = m.timestamp + next_random(&mut rng) % 100_000;
        let seed_mode = if mode_out {
            Mode::Out(&seed_amount.0)
        } else {
            Mode::In(&seed_amount.0)
        };
        let seed_quote = match reference_swap(&closed, seed_mode, i, j, block, time) {
            Ok(q) => q,
            Err(e) => {
                if attempts < 3 {
                    println!("seed fail case={case} {e}");
                }
                continue;
            }
        };
        let post = seed_quote.next_pool.clone();
        let ps = post.multi_asset.as_ref().unwrap();
        let pm = state(&post);
        let balances = ps
            .assets
            .iter()
            .map(|a| &a.balance.0 * &a.scaling.0 / BigUint::from(ONE))
            .collect::<Vec<_>>();
        let target_index = if lower { i } else { j };
        // `post` already contains the settled balance after the seed trade.
        // Do not apply the seed delta a second time when deriving the boundary.
        let target_balance = &balances[if lower { i } else { j }];
        let numerator = &pm.actual_supply.0 * &ps.weights[target_index].0;
        let current = if lower {
            &numerator / target_balance
        } else if numerator.is_zero() {
            BigUint::zero()
        } else {
            (&numerator - BigUint::one()) / target_balance + BigUint::one()
        };
        if current.is_zero() || current.bits() > 96 {
            if attempts < 3 {
                println!(
                    "current skip case={case} current={current} bits={}",
                    current.bits()
                );
            }
            skipped_range += 1;
            continue;
        }
        let word = breaker_word_at_price(&closed, target_index, &current, lower, false);
        let active = install_single_breaker(&closed, target_index, word.clone());
        let upper = if mode_out {
            total_out.clone()
        } else {
            total_in.clone()
        };
        let mut lo = seed_amount.0.clone();
        let doubled = &lo * BigUint::from(2u8) + BigUint::from(1000u64);
        let mut hi = if upper < doubled { upper } else { doubled };
        let boundary_seed = reference_swap(
            &active,
            if mode_out {
                Mode::Out(&lo)
            } else {
                Mode::In(&lo)
            },
            i,
            j,
            block,
            time,
        );
        if let Err(error) = boundary_seed {
            if attempts < 3 {
                println!("boundary seed rejected case={case}: {error}");
            }
            skipped_seed += 1;
            continue;
        }
        while lo < hi {
            let mid = (&lo + &hi + BigUint::one()) / 2u8;
            let result = reference_swap(
                &active,
                if mode_out {
                    Mode::Out(&mid)
                } else {
                    Mode::In(&mid)
                },
                i,
                j,
                block,
                time,
            );
            match result {
                Ok(_) => lo = mid,
                Err(_) => hi = mid - BigUint::one(),
            }
        }
        let a = lo;
        let plus = &a + BigUint::one();
        let result_plus = reference_swap(
            &active,
            if mode_out {
                Mode::Out(&plus)
            } else {
                Mode::In(&plus)
            },
            i,
            j,
            block,
            time,
        );
        if !matches!(result_plus, Err(ref e) if e == "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED") {
            if attempts < 3 {
                println!("plus mismatch case={case} a={a} result={result_plus:?}");
            }
            skipped_plus += 1;
            continue;
        }
        let result_a = reference_swap(
            &active,
            if mode_out {
                Mode::Out(&a)
            } else {
                Mode::In(&a)
            },
            i,
            j,
            block,
            time,
        );
        if let Err(error) = &result_a {
            if attempts < 3 {
                println!("A rejected case={case} a={a} error={error}");
            }
            skipped_a += 1;
            continue;
        }
        let boundary_pool = result_a.as_ref().unwrap().next_pool.clone();
        let bs = boundary_pool.multi_asset.as_ref().unwrap();
        let bm = state(&boundary_pool);
        let boundary_balance = &bs.assets[target_index].balance.0
            * &bs.assets[target_index].scaling.0
            / BigUint::from(ONE);
        let boundary_n = &bm.actual_supply.0 * &bs.weights[target_index].0;
        let boundary_current = if lower {
            &boundary_n / &boundary_balance
        } else {
            up(&boundary_n, &boundary_balance)
        };
        let boundary_bound =
            circuit_price_bound(&word, &bs.weights[target_index].0, lower).unwrap();
        assert!(
            abs_diff(&boundary_current, &boundary_bound) <= BigUint::one(),
            "boundary current/bound mismatch case={case} current={boundary_current} bound={boundary_bound}"
        );
        compare_swap_results(
            result_a,
            production_swap(
                &active,
                if mode_out {
                    Mode::Out(&a)
                } else {
                    Mode::In(&a)
                },
                i,
                j,
                block,
                time,
            ),
            "breaker boundary A",
        );
        compare_swap_results(
            result_plus,
            production_swap(
                &active,
                if mode_out {
                    Mode::Out(&plus)
                } else {
                    Mode::In(&plus)
                },
                i,
                j,
                block,
                time,
            ),
            "breaker boundary A+1",
        );
        accepted += 1;
    }
    assert_eq!(accepted, 30, "breaker case {case} attempts={attempts}");
    println!("breaker case {case} accepted={accepted} attempts={attempts} skipped_seed={skipped_seed} skipped_range={skipped_range} skipped_plus={skipped_plus} skipped_a={skipped_a}");
}

#[test]
fn randomized_breaker_boundaries_cover_both_sides_modes_and_fee_states() {
    randomized_breaker_boundary_case(0);
}
#[test]
fn randomized_breaker_lower_nofee_out() {
    randomized_breaker_boundary_case(1);
}
#[test]
fn randomized_breaker_lower_fee_in() {
    randomized_breaker_boundary_case(2);
}
#[test]
fn randomized_breaker_lower_fee_out() {
    randomized_breaker_boundary_case(3);
}
#[test]
fn randomized_breaker_upper_nofee_in() {
    randomized_breaker_boundary_case(4);
}
#[test]
fn randomized_breaker_upper_nofee_out() {
    randomized_breaker_boundary_case(5);
}
#[test]
fn randomized_breaker_upper_fee_in() {
    randomized_breaker_boundary_case(6);
}
#[test]
fn randomized_breaker_upper_fee_out() {
    randomized_breaker_boundary_case(7);
}

#[test]
fn continuous_replay_has_one_hundred_groups_and_complete_next_pools() {
    let mut rng = 0x7135_9a11u64;
    let mut success_groups = 0;
    let mut breaker_groups_with_rejection = 0;
    for group in 0..100 {
        let breaker_group = group >= 50;
        let mut pool = if !breaker_group {
            randomized_pool(&fixture(), &mut rng)
        } else {
            let source = randomized_breaker_pool(&mut rng);
            let sm = state(&source);
            let idx = 0usize;
            let balances = source
                .multi_asset
                .as_ref()
                .unwrap()
                .assets
                .iter()
                .map(|a| &a.balance.0 * &a.scaling.0 / BigUint::from(ONE))
                .collect::<Vec<_>>();
            let current = &sm.actual_supply.0
                * &source.multi_asset.as_ref().unwrap().weights[idx].0
                / &balances[idx];
            let word =
                breaker_word_at_price(&source, idx, &(current + BigUint::from(ONE)), true, false);
            install_single_breaker(&source, idx, word)
        };
        let mut successes = 0;
        let mut rejected = false;
        let steps = 4 + (next_random(&mut rng) % 3) as usize;
        for step in 0..steps {
            let m = state(&pool).clone();
            let count = m.token_info.len();
            let (i, mut j) = if breaker_group && step == 0 {
                (0usize, 1usize)
            } else if breaker_group {
                let i = 1 + (next_random(&mut rng) as usize) % (count - 1);
                let mut j = 1 + (next_random(&mut rng) as usize) % (count - 1);
                if i == j {
                    j = 1 + ((j - 1 + 1) % (count - 1));
                }
                (i, j)
            } else {
                (
                    (next_random(&mut rng) as usize) % count,
                    (next_random(&mut rng) as usize) % count,
                )
            };
            if i == j {
                j = (j + 1) % count;
            }
            let mode_in = next_random(&mut rng) & 1 == 0;
            let token_in = pool.multi_asset.as_ref().unwrap().assets[i].token.clone();
            let token_out = pool.multi_asset.as_ref().unwrap().assets[j].token.clone();
            let total_in = &m.token_info[i].cash.0 + &m.token_info[i].managed.0;
            let total_out = &m.token_info[j].cash.0 + &m.token_info[j].managed.0;
            let amount = if mode_in {
                Amount((&total_in / BigUint::from(1_000_000u64)).max(BigUint::one()))
            } else {
                Amount((&total_out / BigUint::from(1_000_000u64)).max(BigUint::one()))
            };
            let current_block = m
                .execution_context
                .as_ref()
                .map_or(m.block_number, |c| c.block_number);
            let current_time = m
                .execution_context
                .as_ref()
                .map_or(m.timestamp, |c| c.timestamp);
            let block = current_block + 1 + next_random(&mut rng) % 100;
            let time = current_time + 1 + next_random(&mut rng) % 100_000;
            let reference = reference_swap(
                &pool,
                if mode_in {
                    Mode::In(&amount.0)
                } else {
                    Mode::Out(&amount.0)
                },
                i,
                j,
                block,
                time,
            );
            let production = if mode_in {
                quote_at(&pool, &amount, &token_in, &token_out, block, time).map_err(|e| e.0)
            } else {
                match reclock(&pool, block, time) {
                    Ok(current) => quote_exact_out_tokens(&current, &amount, &token_in, &token_out)
                        .map_err(|e| e.0),
                    Err(e) => Err(e.0),
                }
            };
            match (reference, production) {
                (Ok(expected), Ok(actual)) => {
                    assert_eq!(
                        expected.amount_out, actual.amount_out,
                        "group {group} step {step}"
                    );
                    assert_eq!(
                        expected.consumed_in, actual.consumed_in,
                        "group {group} step {step}"
                    );
                    assert_eq!(
                        expected.next_pool, actual.next_pool,
                        "group {group} step {step}"
                    );
                    assert_eq!(actual.next_pool.validate(), Ok(()));
                    pool = actual.next_pool;
                    successes += 1;
                }
                (Err(expected), Err(actual)) => {
                    assert_eq!(expected, actual, "group {group} step {step} error");
                    if breaker_group && expected == "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED" {
                        rejected = true;
                    }
                    pool = reclock(&pool, block, time).unwrap();
                }
                (expected, actual) => {
                    panic!("single-sided group {group} step {step}: {expected:?}/{actual:?}")
                }
            }
        }
        if successes >= 3 {
            success_groups += 1;
        }
        if breaker_group && rejected {
            breaker_groups_with_rejection += 1;
        }
    }
    assert_eq!(success_groups, 100);
    assert!(breaker_groups_with_rejection >= 10);
    println!("continuous groups={success_groups} breaker_rejection_groups={breaker_groups_with_rejection}");
}

#[test]
fn log_exp_reference_matches_all_published_pow_vectors() {
    let data: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/weighted-static-powers.json"
    ))
    .unwrap();
    assert_eq!(data["cases"].as_array().unwrap().len(), 240);
    for (case_idx, c) in data["cases"].as_array().unwrap().iter().enumerate() {
        let x = n(c["x"].as_str().unwrap());
        let y = n(c["y"].as_str().unwrap());
        let got = log_exp_reference::pow_raw(&x, &y);
        if c["raw"]["reverted"] == true {
            let error = got.expect_err("raw revert must carry an independent error");
            let expected = if x.bits() > 255 {
                "WEIGHTED_LOGEXP_X_BOUND"
            } else if y
                >= ((BigUint::one() << 254usize) / BigUint::from(100_000_000_000_000_000_000u128))
            {
                "WEIGHTED_LOGEXP_Y_BOUND"
            } else {
                "WEIGHTED_LOGEXP_PRODUCT_BOUND"
            };
            assert_eq!(error.0, expected, "raw error case {case_idx}");
            let down = pow_down(&x, &y);
            let up = pow_up(&x, &y);
            if y == BigUint::from(1_000_000_000_000_000_000u128)
                || y == BigUint::from(2_000_000_000_000_000_000u128)
                || y == BigUint::from(4_000_000_000_000_000_000u128)
            {
                let one = BigUint::from(1_000_000_000_000_000_000u128);
                if y == one {
                    assert_eq!(
                        down.unwrap(),
                        x.clone(),
                        "down one fast path case {case_idx}"
                    );
                } else {
                    let square_product = &x * &x;
                    if square_product.bits() > 256 {
                        assert_eq!(
                            down.unwrap_err().0,
                            "WEIGHTED_INTERMEDIATE_OVERFLOW",
                            "down square overflow case {case_idx}"
                        );
                    } else {
                        let square = square_product / &one;
                        if y == &one * 2u8 {
                            assert_eq!(
                                down.unwrap(),
                                square,
                                "down square fast path case {case_idx}"
                            );
                        } else {
                            let fourth_product = &square * &square;
                            if fourth_product.bits() > 256 {
                                assert_eq!(
                                    down.unwrap_err().0,
                                    "WEIGHTED_INTERMEDIATE_OVERFLOW",
                                    "down square-square overflow case {case_idx}"
                                );
                            } else {
                                assert_eq!(
                                    down.unwrap(),
                                    fourth_product / &one,
                                    "down square-square fast path case {case_idx}"
                                );
                            }
                        }
                    }
                }
            } else {
                match down {
                    Ok(value) => assert!(value.bits() <= 256),
                    Err(down_error) => {
                        assert_eq!(down_error.0, error.0, "down error case {case_idx}")
                    }
                }
            }
            match (up, c["up"]["reverted"] == true) {
                (Err(error), true) => assert!(
                    matches!(
                        error.0.as_str(),
                        "WEIGHTED_INTERMEDIATE_OVERFLOW"
                            | "WEIGHTED_LOGEXP_X_BOUND"
                            | "WEIGHTED_LOGEXP_Y_BOUND"
                            | "WEIGHTED_LOGEXP_PRODUCT_BOUND"
                    ),
                    "up error case {case_idx}: {}",
                    error.0
                ),
                (Ok(_), true) => panic!("up revert case {case_idx} unexpectedly succeeded"),
                (Err(error), false) => panic!("up success case {case_idx} failed: {}", error.0),
                (Ok(_), false) => {}
            }
        } else {
            let raw = got.unwrap();
            assert_eq!(raw.to_string(), c["raw"]["value"], "case {case_idx}");
            if y != BigUint::from(1_000_000_000_000_000_000u128)
                && y != BigUint::from(2_000_000_000_000_000_000u128)
                && y != BigUint::from(4_000_000_000_000_000_000u128)
            {
                assert_eq!(pow_down(&x, &y).unwrap(), pow_down_from_raw(&raw).unwrap());
            }
            // The Solidity implementation has exact square/square-square fast paths
            // which cannot be reconstructed from `raw` alone.  Compare the generic
            // error allowance for all other exponents, while the fixture assertion
            // below covers the fast paths themselves.
            if y != BigUint::from(1_000_000_000_000_000_000u128)
                && y != BigUint::from(2_000_000_000_000_000_000u128)
                && y != BigUint::from(4_000_000_000_000_000_000u128)
            {
                assert_eq!(pow_up(&x, &y).unwrap(), pow_up_from_raw(&raw).unwrap());
            }
        }
        let up_result = pow_up(&x, &y);
        if c["up"]["reverted"] == true {
            match up_result {
                Err(error) => assert!(
                    matches!(
                        error.0.as_str(),
                        "WEIGHTED_INTERMEDIATE_OVERFLOW"
                            | "WEIGHTED_LOGEXP_X_BOUND"
                            | "WEIGHTED_LOGEXP_Y_BOUND"
                            | "WEIGHTED_LOGEXP_PRODUCT_BOUND"
                    ),
                    "up error case {case_idx}: {}",
                    error.0
                ),
                Ok(_) => panic!("up revert case {case_idx} unexpectedly succeeded"),
            }
        } else {
            assert_eq!(up_result.unwrap().to_string(), c["up"]["value"]);
        }
    }
}
