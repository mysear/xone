//! Independent oracle for the published 20230411 ManagedPool. Sources under
//! integration/tools/reference/balancer-managed-v2-aum/build-info:
//! ManagedPoolFactory.json.gz, input.sources contracts/{WeightedMath,
//! managed/ManagedPool,managed/ManagedPoolStorageLib,managed/ManagedPoolTokenStorageLib}.sol
//! and Vault.json.gz (BalanceAllocation). Calibrate against the original node
//! receipts, raw getters and full projected pools in test/contracts/managed-v2-*.
//! Only the existing independent LogExpMath translation supplies powers.

#[path = "managed_v2_bpt_random_differential/aum.rs"]
mod aum;
// calculate_exact_out is crate-private. Compile the actual kernel and its
// private dependency in this test crate only on the side under test. The
// oracle below continues to use the independent log_exp_reference module.
#[allow(dead_code)]
#[path = "../src/balancer_log_exp.rs"]
mod balancer_log_exp;
#[allow(dead_code)]
#[path = "../src/managed_v2_bpt.rs"]
mod bpt_kernel;
#[path = "managed_v2_bpt_random_differential/breaker.rs"]
mod breaker;
#[allow(dead_code)] // Shared module also exposes helpers for raw power vectors.
#[path = "support/log_exp_reference.rs"]
mod log_exp_reference;

use log_exp_reference::{pow_down, pow_up};
use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use serde_json::Value;
use std::sync::OnceLock;
use xone_domain::{
    managed_v2_bpt_state::ManagedV2AllowlistMember,
    managed_v2_state::{BalancerManagedV2State, ManagedV2ExecutionContext},
    Amount, Pool,
};
use xone_protocol_math::{
    managed_v2_pool::{self as production, BptExecution},
    Swap,
};

const ONE: u64 = 1_000_000_000_000_000_000;
const YEAR: u64 = 365 * 86400;
const ACTOR: &str = "0x1eff47bc3a10a45d4b230b5d10e37751fe6aa718";
const ZERO: &str = "0x0000000000000000000000000000000000000000";

fn state(p: &Pool) -> &BalancerManagedV2State {
    p.multi_asset.as_ref().unwrap().managed_v2.as_ref().unwrap()
}
fn state_mut(p: &mut Pool) -> &mut BalancerManagedV2State {
    p.multi_asset.as_mut().unwrap().managed_v2.as_mut().unwrap()
}
fn fixture(name: &str) -> Value {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/contracts")
        .join(name);
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}
fn up(n: &BigUint, d: &BigUint) -> BigUint {
    (n + d - 1u8) / d
}
fn md(x: &BigUint, y: &BigUint) -> BigUint {
    x * y / ONE
}
fn pow10(n: u32) -> BigUint {
    BigUint::from(10u8).pow(n)
}
fn field(word: &BigUint, offset: usize, width: usize) -> BigUint {
    (word >> offset) & ((BigUint::one() << width) - 1u8)
}
fn next_random(seed: &mut u64) -> u64 {
    // SplitMix64. Each test owns its stream, including its generation budget.
    *seed = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut x = *seed;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}
fn log_uniform(seed: &mut u64, cap: &BigUint) -> BigUint {
    // Choose an octave then a uniform candidate n within it. Accept with
    // probability 2^k/n, for discrete log-uniform mass proportional to 1/n.
    // Integer sampling also avoids platform-dependent floating-point ties.
    assert!(!cap.is_zero() && cap.bits() <= 128);
    let draw = |rng: &mut u64| (u128::from(next_random(rng)) << 64) | u128::from(next_random(rng));
    let limit = cap.to_u128().unwrap();
    loop {
        let base = 1u128 << (next_random(seed) % cap.bits());
        let n = base | (draw(seed) & (base - 1));
        if n <= limit && draw(seed) % n < base {
            return n.into();
        }
    }
}

fn now(m: &BalancerManagedV2State) -> (u64, u64) {
    m.execution_context
        .as_ref()
        .map_or((m.block_number, m.timestamp), |c| {
            (c.block_number, c.timestamp)
        })
}

// GradualValueChange floors the absolute delta before applying the sign.
// We read the two word layouts directly, never normalize intermediate weights.
fn project_schedule(p: &mut Pool, time: u64) {
    let s = p.multi_asset.as_mut().unwrap();
    let Some(schedule) = &s.managed_v2.as_ref().unwrap().schedule else {
        return;
    };
    let pool_word = &schedule.pool_state_word.0;
    let progress = |offset| {
        let begin = field(pool_word, offset, 32).to_u64().unwrap();
        let end = field(pool_word, offset + 32, 32).to_u64().unwrap();
        if time >= end {
            BigUint::from(ONE)
        } else {
            BigUint::from(time.saturating_sub(begin)) * ONE / (end - begin)
        }
    };
    let interpolate = |x: BigUint, y: BigUint, q: &BigUint| {
        if x > y {
            &x - md(&(&x - y), q)
        } else {
            &x + md(&(y - &x), q)
        }
    };
    let w = progress(0);
    for ((weight, asset), row) in s
        .weights
        .iter_mut()
        .zip(&mut s.assets)
        .zip(&schedule.tokens)
    {
        let t = &row.state_word.0;
        weight.0 = interpolate(field(t, 0, 64), field(t, 64, 64), &w);
        asset.scaling.0 = pow10(18 + field(t, 128, 5).to_u32().unwrap());
    }
    p.fee_numerator = interpolate(
        field(pool_word, 128, 62),
        field(pool_word, 190, 62),
        &progress(64),
    )
    .to_u64()
    .unwrap();
}

fn reclock(p: &Pool, block: u64, time: u64) -> Result<Pool, String> {
    let m = p
        .multi_asset
        .as_ref()
        .and_then(|s| s.managed_v2.as_ref())
        .ok_or("MANAGED_V2_PROFILE")?;
    if m.token_info
        .iter()
        .any(|i| i.last_change_block > u32::MAX as u64)
    {
        return Err("MANAGED_V2_VAULT_BLOCK_WIDTH".into());
    }
    breaker::verify(p)?;
    let (h, t) = now(m);
    if aum::pending(m, t)? != m.pending_aum.0
        || &m.virtual_supply.0 + &m.pending_aum.0 != m.actual_supply.0
    {
        return Err("MANAGED_V2_AUM_VIEW_MISMATCH".into());
    }
    if block < h
        || time < t.max(m.last_collection_timestamp as u64)
        || time > u64::MAX / 1000
        || m.token_info.iter().any(|i| i.last_change_block > block)
    {
        return Err("MANAGED_V2_EXECUTION_CONTEXT".into());
    }
    let mut q = p.clone();
    let n = state_mut(&mut q);
    n.execution_context = Some(ManagedV2ExecutionContext {
        block_number: block,
        timestamp: time,
    });
    n.pending_aum.0 = aum::pending(m, time)?;
    n.actual_supply.0 = &n.virtual_supply.0 + &n.pending_aum.0;
    n.paused = m.paused && time <= m.buffer_period_end;
    n.vault_paused = m.vault_paused && time <= m.vault_buffer_period_end;
    project_schedule(&mut q, time);
    breaker::refresh(&mut q)?;
    Ok(q)
}

// WeightedMath single-token identities. The two paths are grouped by which
// currency is fixed, rather than by the operation. T is 10^18.
// For a fixed token delta d, both operations use the same proportional
// allowance: floor(B * floor(floor(d*T/B) * w/T) / T). This follows from
// ceil((B-d)*T/B) = T - floor(d*T/B) on the exit side.
#[derive(Debug)]
struct Quote {
    input: BigUint,
    output: BigUint,
    scaled: BigUint,
}
fn checked(n: BigUint) -> Result<BigUint, String> {
    if n.bits() > 256 {
        Err("MANAGED_V2_BPT_UINT256_OVERFLOW".into())
    } else {
        Ok(n)
    }
}
fn decrease(x: &BigUint, d: &BigUint) -> Result<BigUint, String> {
    if x < d {
        Err("MANAGED_V2_BPT_UNDERFLOW".into())
    } else {
        Ok(x - d)
    }
}
fn price(p: &Pool, join: bool, out: bool, i: usize, amount: &BigUint) -> Result<Quote, String> {
    let s = p.multi_asset.as_ref().unwrap();
    let m = state(p);
    let unit = BigUint::from(ONE);
    let factor = &s.assets[i].scaling.0 / ONE;
    let raw = &s.assets[i].balance.0;
    let supply = &m.actual_supply.0;
    let w = &s.weights[i].0;
    let fee = p.fee_numerator;
    if amount.bits() > 256 {
        return Err("MANAGED_V2_BPT_UINT256_OVERFLOW".into());
    }
    if amount.is_zero() {
        return Err(if out {
            "EXACT_OUT_ZERO_OUTPUT"
        } else {
            "ZERO_INPUT"
        }
        .into());
    }
    if raw.is_zero() {
        return Err("INSUFFICIENT_LIQUIDITY".into());
    }
    let balance = raw * &factor;
    // Gross-up of the taxable part is exactly ceil(t*f/(T-f)) extra.
    let extra = |tax: &BigUint| -> Result<BigUint, String> {
        let gross = checked(tax * ONE)?;
        if fee == ONE {
            return Err("MANAGED_V2_BPT_ZERO_DIVISION".into());
        }
        Ok(up(&gross, &BigUint::from(ONE - fee)) - tax)
    };
    let (token, bpt, scaled) = if join != out {
        let d = checked(amount * &s.assets[i].scaling.0)? / ONE;
        let ratio = &d * ONE / &balance;
        let pro_rata = md(&ratio, w);
        let tax = if ratio == pro_rata {
            BigUint::zero()
        } else {
            &d - md(&balance, &pro_rata)
        };
        let changed = if join {
            &balance + &d - up(&(&tax * fee), &unit)
        } else {
            decrease(&balance, &(&d + extra(&tax)?))?
        };
        let base = checked(changed * ONE)? / &balance;
        let power = pow_down(&base, w).map_err(|e| e.0)?;
        let bpt = if join {
            checked(supply * (power.max(unit.clone()) - &unit))? / ONE
        } else {
            up(&checked(supply * (&unit - power))?, &unit)
        };
        (amount.clone(), bpt, d)
    } else {
        // A fixed BPT delta selects the inverse exponent. Both powers round
        // up, with reciprocal weight UP for deposits and DOWN for withdrawals.
        let after = if join {
            checked(supply + amount)?
        } else {
            decrease(supply, amount)?
        };
        let ratio = up(&checked(after * ONE)?, supply);
        if ratio > &unit * 3u8 {
            return Err("MANAGED_V2_BPT_MAX_INVARIANT_RATIO".into());
        }
        if ratio < &unit * 7u8 / 10u8 {
            return Err("MANAGED_V2_BPT_MIN_INVARIANT_RATIO".into());
        }
        let exponent = if join {
            up(&(&unit * &unit), w)
        } else {
            &unit * &unit / w
        };
        let power = pow_up(&ratio, &exponent).map_err(|e| e.0)?;
        let free = if join {
            up(&checked(&balance * (power - &unit))?, &unit)
        } else {
            &balance * (&unit - power.min(unit.clone())) / ONE
        };
        let tax = &free - md(&free, w);
        let d = if join {
            &free + extra(&tax)?
        } else {
            // ceil(t*(T-f)/T) retains t - floor(t*f/T).
            &free - &tax * fee / ONE
        };
        let raw = if join {
            up(&checked(&d * ONE)?, &s.assets[i].scaling.0)
        } else {
            &d / &factor
        };
        (raw, amount.clone(), d)
    };
    let (input, output) = if join { (token, bpt) } else { (bpt, token) };
    Ok(Quote {
        input,
        output,
        scaled,
    })
}

// Wallet movements are accounted for by address. This keeps self-transfers,
// coincident collector/manager addresses and Vault aliases in the same model.
fn transfer(
    balance: &mut Amount,
    who: &str,
    from: &str,
    to: &str,
    value: &BigUint,
) -> Result<(), String> {
    if who == from {
        if balance.0 < *value {
            return Err("MANAGED_V2_BPT_INSUFFICIENT_BALANCE".into());
        }
        balance.0 -= value;
    }
    if who == to {
        balance.0 += value;
        if balance.0.bits() > 256 {
            return Err("MANAGED_V2_UINT256_OVERFLOW".into());
        }
    }
    Ok(())
}

fn reference(
    p: &Pool,
    out: bool,
    amount: &BigUint,
    from: &str,
    to: &str,
    e: BptExecution,
) -> Result<Swap, String> {
    if !matches!(
        p.protocol.as_str(),
        "balancer-v2-managed-bpt" | xone_domain::managed_v2_circuit_state::PROTOCOL
    ) {
        return Err("MANAGED_V2_BPT_PROFILE".into());
    }
    for a in [e.sender, e.recipient] {
        if a.len() != 42
            || !a.starts_with("0x")
            || !a[2..]
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("POOL_ADDRESS_NOT_CANONICAL".into());
        }
        if a == ZERO {
            return Err("MANAGED_V2_BPT_ZERO_FUNDS_ADDRESS".into());
        }
    }
    let current = reclock(p, e.block_number, e.timestamp)?;
    let m = state(&current);
    let b = m.bpt.as_ref().unwrap();
    if !(m.swaps_enabled && b.join_exit_enabled) {
        return Err("MANAGED_V2_BPT_SWAPS_OR_JOIN_EXIT_DISABLED".into());
    }
    if m.paused || m.vault_paused {
        return Err("MANAGED_V2_PAUSED".into());
    }
    let join = to == p.pool_id;
    if join == (from == p.pool_id) {
        return Err("MANAGED_V2_BPT_PAIR".into());
    }
    if join && m.allowlist_enabled {
        match b.allowlist_members.iter().find(|x| x.address == e.sender) {
            None => return Err("MANAGED_V2_BPT_MEMBER_UNKNOWN".into()),
            Some(x) if !x.allowed => return Err("MANAGED_V2_BPT_ADDRESS_NOT_ALLOWLISTED".into()),
            Some(_) => {}
        }
    }
    let mut next = aum::collect(&current, e.block_number, e.timestamp)?;
    let s = next.multi_asset.as_ref().unwrap();
    let i = s
        .assets
        .iter()
        .position(|a| a.token == if join { from } else { to })
        .ok_or("MANAGED_V2_BPT_UNDERLYING_TOKEN")?;
    let a = &s.assets[i];
    if join && !out && m.circuit_breakers.is_none() && checked(&a.balance.0 + amount)?.bits() > 112
    {
        return Err("MANAGED_V2_BPT_VAULT_UINT112".into());
    }
    let q = price(&next, join, out, i, amount)?;
    breaker::check(&next, i, join, &q)?;
    let next_data = &mut *next;
    let s = next_data.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    let info = &mut m.token_info[i];
    let (bpt_from, bpt_to, bpt) = if join {
        if (&q.input + &s.assets[i].balance.0).bits() > 112 {
            return Err("MANAGED_V2_BPT_VAULT_UINT112".into());
        }
        if q.output > m.vault_bpt_cash.0 {
            return Err("MANAGED_V2_BPT_INSUFFICIENT_BALANCE".into());
        }
        m.vault_bpt_cash.0 -= &q.output;
        info.cash.0 += &q.input;
        transfer(
            &mut info.vault_actual_balance,
            &s.vault,
            e.sender,
            &s.vault,
            &q.input,
        )?;
        (s.vault.as_str(), e.recipient, &q.output)
    } else {
        if q.output > info.cash.0 {
            return Err("MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH".into());
        }
        m.vault_bpt_cash.0 += &q.input;
        if m.vault_bpt_cash.0.bits() > 112 {
            return Err("MANAGED_V2_BPT_VAULT_UINT112".into());
        }
        info.cash.0 -= &q.output;
        transfer(
            &mut info.vault_actual_balance,
            &s.vault,
            &s.vault,
            e.recipient,
            &q.output,
        )?;
        (e.sender, s.vault.as_str(), &q.input)
    };
    let mut wallets = std::collections::BTreeMap::from([
        (&s.vault, m.vault_bpt_actual_balance.clone()),
        (&m.manager, m.manager_bpt_balance.clone()),
        (
            &m.protocol_collector,
            m.protocol_collector_bpt_balance.clone(),
        ),
    ]);
    for (who, balance) in &mut wallets {
        transfer(balance, who, bpt_from, bpt_to, bpt)?;
    }
    m.vault_bpt_actual_balance = wallets[&s.vault].clone();
    m.manager_bpt_balance = wallets[&m.manager].clone();
    m.protocol_collector_bpt_balance = wallets[&m.protocol_collector].clone();
    if m.vault_bpt_cash.0 > m.total_supply.0 {
        return Err("MANAGED_V2_BPT_INSUFFICIENT_BALANCE".into());
    }
    m.virtual_supply.0 = &m.total_supply.0 - &m.vault_bpt_cash.0;
    m.actual_supply = m.virtual_supply.clone();
    if m.virtual_supply.0 < m.bpt.as_ref().unwrap().minimum_bpt_locked.0 {
        return Err("MANAGED_V2_BPT_SOURCE_FIELDS".into());
    }
    if m.vault_bpt_actual_balance.0 < m.vault_bpt_cash.0
        || m.vault_bpt_actual_balance.0 > m.total_supply.0
    {
        return Err("MANAGED_V2_ACTUAL_BPT_BALANCE".into());
    }
    if info.vault_actual_balance.0 < info.cash.0 {
        return Err("MANAGED_V2_ACTUAL_TOKEN_BALANCE".into());
    }
    if wallets.values().map(|x| &x.0).sum::<BigUint>() > m.total_supply.0 {
        return Err("MANAGED_V2_WALLET_SUPPLY".into());
    }
    let block = e.block_number as u32 as u64;
    info.last_change_block = block;
    m.bpt.as_mut().unwrap().bpt_last_change_block = block;
    s.assets[i].balance.0 = &info.cash.0 + &info.managed.0;
    next_data.reserve0 = s.assets[0].balance.clone();
    next_data.reserve1 = s.assets[1].balance.clone();
    Ok(Swap {
        consumed_in: Amount(q.input),
        amount_out: Amount(q.output),
        remaining_in: Amount::zero(),
        next_pool: next,
    })
}

fn match_swap(expected: &Result<Swap, String>, actual: xone_domain::Result<Swap>, context: &str) {
    match (expected, actual) {
        (Ok(want), Ok(got)) => {
            assert_eq!(got.consumed_in, want.consumed_in, "{context} spent");
            assert_eq!(got.amount_out, want.amount_out, "{context} received");
            assert_eq!(got.remaining_in, want.remaining_in, "{context} change");
            assert_eq!(got.next_pool, want.next_pool, "{context} entire pool");
        }
        (Err(want), Err(got)) => assert_eq!(&got.0, want, "{context}"),
        (Ok(_), Err(got)) => panic!("{context} unexpected rejection {}", got.0),
        (Err(want), Ok(_)) => panic!("{context} expected rejection {want}"),
    }
}
fn compare_tokens(
    p: &Pool,
    out: bool,
    n: &BigUint,
    from: &str,
    to: &str,
    e: BptExecution,
) -> Result<Swap, String> {
    let expected = reference(p, out, n, from, to, e);
    let a = Amount(n.clone());
    let context = format!("out={out} {from}->{to} n={n} {e:?}");
    let actual = if out {
        production::quote_bpt_exact_out_at(p, &a, from, to, e)
    } else {
        production::quote_bpt_exact_in_at(p, &a, from, to, e)
    };
    match_swap(&expected, actual, &context);
    if out && (e.block_number, e.timestamp) == now(state(p)) {
        match_swap(
            &expected,
            production::quote_bpt_exact_out(p, &a, from, to, e.sender, e.recipient),
            &context,
        );
    }
    expected
}
fn compare(
    p: &Pool,
    join: bool,
    out: bool,
    i: usize,
    amount: &BigUint,
    e: BptExecution,
) -> Result<Swap, String> {
    let token = p.multi_asset.as_ref().unwrap().assets[i].token.as_str();
    let bpt = p.pool_id.as_str();
    let (from, to) = if join { (token, bpt) } else { (bpt, token) };
    compare_tokens(p, out, amount, from, to, e)
}

fn derived(source: &Pool, observed: &Pool) -> Pool {
    let mut expected = observed.clone();
    let m = state_mut(&mut expected);
    m.execution_context = Some(ManagedV2ExecutionContext {
        block_number: m.block_number,
        timestamp: m.timestamp,
    });
    m.block_number = state(source).block_number;
    m.block_hash = state(source).block_hash.clone();
    m.timestamp = state(source).timestamp;
    expected
}

fn weights(seed: &mut u64, count: usize) -> Vec<u64> {
    // Random simplex with one percent reserved for each token; deliberately
    // include the limiting weights as well as non-integral percentages.
    let lo = ONE / 100;
    let first = match next_random(seed) % 6 {
        0 => lo,
        1 if count <= 4 => 97 * lo,
        _ => lo + next_random(seed) % ((100 - count as u64).min(96) * lo),
    };
    let rest = ONE - first - lo * (count as u64 - 1);
    let mut points = vec![0, rest];
    points.extend((2..count).map(|_| next_random(seed) % (rest + 1)));
    points.sort_unstable();
    let mut w = vec![first];
    w.extend(points.windows(2).map(|p| p[1] - p[0] + lo));
    if let Some(i) = w.iter().position(|x| *x > 97 * lo) {
        w[0] += w[i] - 97 * lo;
        w[i] = 97 * lo;
    }
    w
}
fn random_pool(seed: &mut u64) -> Pool {
    generate_pool(seed, None)
}

fn generate_pool(seed: &mut u64, first_weight: Option<u64>) -> Pool {
    static BASE: OnceLock<Pool> = OnceLock::new();
    let mut p = BASE
        .get_or_init(|| {
            serde_json::from_value(
                fixture("managed-v2-bpt-wire.json")["snapshot"]["pools"][0].clone(),
            )
            .unwrap()
        })
        .clone();
    let data = &mut *p;
    let s = data.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    let (count, decimals, w0) = if let Some(w) = first_weight {
        // Large fixed-BPT trades use a two-token pool with 18 decimals
        // on the selected asset to retain the last bits of the power.
        (2, 2, vec![w, ONE - w])
    } else {
        let count = 2 + (next_random(seed) % 7) as usize;
        let decimals = (next_random(seed) % 3) as usize;
        (count, decimals, weights(seed, count))
    };
    let schedule = m.schedule.as_mut().unwrap();
    let w1 = weights(seed, count);
    let t = m.timestamp;
    m.gradual_weight_end = t + 1 + next_random(seed) % YEAR;
    m.gradual_fee_end = t + 1 + next_random(seed) % YEAR;
    let fee = |rng: &mut u64| 1_000_000_000_000 + next_random(rng) % 949_999_000_000_000_001;
    data.fee_numerator = fee(seed);
    schedule.pool_state_word.0 = BigUint::from(t)
        | (BigUint::from(m.gradual_weight_end) << 32usize)
        | (BigUint::from(t) << 64usize)
        | (BigUint::from(m.gradual_fee_end) << 96usize)
        | (BigUint::from(data.fee_numerator) << 128usize)
        | (BigUint::from(fee(seed)) << 190usize)
        | (BigUint::from(9u8) << 252usize);
    s.assets.resize(count, s.assets[0].clone());
    s.weights = w0.iter().map(|w| Amount((*w).into())).collect();
    m.token_info.resize(count, m.token_info[0].clone());
    schedule.tokens.resize(count, schedule.tokens[0].clone());
    for i in 0..count {
        let d = [6, 8, 18][(i + decimals) % 3];
        let a = &mut s.assets[i];
        a.token = format!("0x{:040x}", 0xa000 + i);
        a.balance.0 = BigUint::from(100_000 + next_random(seed) % 99_900_000) * pow10(d)
            + next_random(seed) % 1_000_000;
        a.scaling.0 = pow10(36 - d);
        let info = &mut m.token_info[i];
        info.managed.0 = &a.balance.0 * (next_random(seed) % 1501) / 10000u32;
        info.cash.0 = &a.balance.0 - &info.managed.0;
        info.asset_manager = m.manager.clone();
        // Wallet surplus also permits legitimate Vault self-transfers.
        info.vault_actual_balance.0 =
            &info.cash.0 + &a.balance.0 * (100 + next_random(seed) % 500) / 100u8;
        info.last_change_block = next_random(seed) % m.block_number;
        let row = &mut schedule.tokens[i];
        row.token = a.token.clone();
        row.state_word.0 = BigUint::from(w0[i])
            | (BigUint::from(w1[i]) << 64usize)
            | (BigUint::from(18 - d) << 128usize);
    }
    data.token0 = s.assets[0].token.clone();
    data.token1 = s.assets[1].token.clone();
    data.reserve0 = s.assets[0].balance.clone();
    data.reserve1 = s.assets[1].balance.clone();
    m.virtual_supply.0 =
        BigUint::from(1000 + next_random(seed) % 999_000) * ONE + next_random(seed);
    m.vault_bpt_cash.0 =
        (BigUint::one() << 110usize) + (BigUint::from(next_random(seed)) << 45usize);
    m.total_supply.0 = &m.virtual_supply.0 + &m.vault_bpt_cash.0;
    let share = |rng: &mut u64| &m.virtual_supply.0 * (10 + next_random(rng) % 15) / 100u8;
    m.manager_bpt_balance.0 = share(seed);
    m.protocol_collector_bpt_balance.0 = share(seed);
    m.vault_bpt_actual_balance.0 = &m.vault_bpt_cash.0 + share(seed);
    m.management_aum_fee.0 = (next_random(seed) % (95 * (ONE / 100) + 1)).into();
    m.cached_protocol_aum_percentage.0 = (next_random(seed) % (ONE + 1)).into();
    m.last_collection_timestamp = (t - next_random(seed) % (3 * YEAR)) as u32;
    m.pending_aum.0 = aum::pending(m, t).unwrap();
    m.actual_supply.0 = &m.virtual_supply.0 + &m.pending_aum.0;
    p
}

fn allow(p: &mut Pool, member: &str, allowed: Option<bool>) {
    let m = state_mut(p);
    m.allowlist_enabled = true;
    m.schedule.as_mut().unwrap().pool_state_word.0 |= BigUint::one() << 253usize;
    m.bpt.as_mut().unwrap().allowlist_members = allowed
        .into_iter()
        .map(|allowed| ManagedV2AllowlistMember {
            address: member.into(),
            allowed,
        })
        .collect();
}

fn execution(p: &Pool) -> BptExecution<'static> {
    let (block_number, timestamp) = now(state(p));
    BptExecution {
        sender: ACTOR,
        recipient: ACTOR,
        block_number,
        timestamp,
    }
}

fn large_trade_pool(seed: &mut u64, percent: u64) -> Pool {
    let w = percent * (ONE / 100);
    assert_ne!(u128::from(ONE).pow(2) % u128::from(w), 0);
    let mut p = generate_pool(seed, Some(w));
    // Even at the 3x invariant bound the gross deposit must fit uint112.
    // At 3% weight the balance multiplier can reach 3^(100/3), before
    // charging up to 95% fees. For 7% and 97% keep a much larger balance.
    let balance = if percent == 3 {
        BigUint::from(1_000_000_000_000_000 + next_random(seed) % 1_000_000_000_000_000)
    } else {
        BigUint::from(1_000_000 + next_random(seed) % 1_000_000) * ONE
    };
    p.reserve0 = Amount(balance);
    p.multi_asset.as_mut().unwrap().assets[0].balance = p.reserve0.clone();
    let cash = p.reserve0.clone();
    let m = state_mut(&mut p);
    m.token_info[0].cash = cash.clone();
    m.token_info[0].managed = Amount::zero();
    m.token_info[0].vault_actual_balance = cash;
    // Leave at least 30% of actual supply outside observed wallets for
    // the sender, while retaining a real, nonzero AUM collection interval.
    m.vault_bpt_actual_balance = m.vault_bpt_cash.clone();
    m.last_collection_timestamp = (m.timestamp - 1 - next_random(seed) % 86_400) as u32;
    m.pending_aum.0 = aum::pending(m, m.timestamp).unwrap();
    m.actual_supply.0 = &m.virtual_supply.0 + &m.pending_aum.0;
    p
}

#[test]
fn random_boundary_large_bpt_ratios() {
    let mut seed = 0xb81a_3ee5_9970_60ea;
    let mut counts = [[0; 2]; 3];
    for (row, percent) in counts.iter_mut().zip([3, 7, 97]) {
        for _ in 0..72 {
            let p = large_trade_pool(&mut seed, percent);
            let supply = &state(&p).actual_supply.0;
            // Fixed BPT flows probe reciprocal-weight rounding in opposite
            // directions. Select both independently, in ppm of actual supply.
            let target = supply * (500_001 + next_random(&mut seed) % 1_500_000) / 1_000_000u64;
            let input = supply * (100_001 + next_random(&mut seed) % 200_000) / 1_000_000u64;
            let e = execution(&p);
            let join = compare(&p, true, true, 0, &target, e).unwrap();
            assert!(!join.consumed_in.0.is_zero());
            row[0] += 1;
            let exit = compare(&p, false, false, 0, &input, e).unwrap();
            assert!(!exit.amount_out.0.is_zero());
            row[1] += 1;
        }
    }
    assert_eq!(counts, [[72; 2]; 3]);
}

fn max_join_cases(mut check: impl FnMut(&Pool, &BigUint) -> Result<BigUint, String>) {
    let mut seed = 0x38cc_fce1_a0c5_814a;
    let mut states = std::collections::BTreeSet::new();
    for percent in [3, 7, 97] {
        for _ in 0..8 {
            let p = large_trade_pool(&mut seed, percent);
            let supply = &state(&p).actual_supply.0;
            // divUp((S + 2S), S) = 3 exactly. One further BPT wei
            // forces divUp to exceed 3 even for very large S.
            let target = supply * 2u8;
            assert!(!check(&p, &target).unwrap().is_zero());
            assert_eq!(
                check(&p, &(target + 1u8)).unwrap_err(),
                "MANAGED_V2_BPT_MAX_INVARIANT_RATIO"
            );
            states.insert(supply.clone());
        }
    }
    assert_eq!(states.len(), 24);
}

#[test]
fn random_boundary_max_invariant_ratio_pool() {
    max_join_cases(|p, target| {
        compare(p, true, true, 0, target, execution(p)).map(|q| q.consumed_in.0)
    });
}

#[test]
fn random_boundary_max_invariant_ratio_kernel() {
    max_join_cases(|p, target| {
        let expected = price(p, true, true, 0, target).map(|q| (q.input, q.scaled));
        let s = p.multi_asset.as_ref().unwrap();
        let m = state(p);
        let args = bpt_kernel::BptSwapInputs {
            cash: &m.token_info[0].cash.0,
            managed: &m.token_info[0].managed.0,
            weight: &s.weights[0].0,
            scaling: &s.assets[0].scaling.0,
            fee: &BigUint::from(p.fee_numerator),
            actual_supply: &m.actual_supply.0,
        };
        let got = bpt_kernel::calculate_exact_out(args, target, true)
            .map(|q| (q.amount_in, q.scaled_underlying))
            .map_err(|e| e.0);
        assert_eq!(got, expected, "GIVEN_OUT join target={target}");
        got.map(|(amount, _)| amount)
    });
}

// ExactOut uses a different rounding path from ExactIn. Quantify both kinds
// of discrepancy against the *first* ExactIn input meeting each arbitrary
// target. This search happens after quoting, never to select a target.
// ExactIn and ExactOut also charge on different taxable bases: the BPT-
// fixed path weights the fee-free power result, whereas the token-fixed
// path weights the gross token change. Thus the gap can exceed one unit.
fn exact_in_minimum(p: &Pool, join: bool, i: usize, target: &BigUint, x: &BigUint) -> BigUint {
    let enough =
        |n: &BigUint| !n.is_zero() && price(p, join, false, i, n).unwrap().output >= *target;
    let mut high = x.clone();
    let mut low = BigUint::zero();
    if enough(x) {
        if !enough(&(x - 1u8)) {
            return x.clone();
        }
        high -= 1u8;
    } else {
        while !enough(&high) {
            low = high.clone();
            high *= 2u8;
        }
    }
    while &low + 1u8 < high {
        let mid = (&high + &low) >> 1usize;
        if enough(&mid) {
            high = mid
        } else {
            low = mid
        }
    }
    assert!(enough(&high) && !enough(&low));
    high
}

#[test]
fn randomized_four_way_bpt_quotes_and_inverse_rounding() {
    for join in [true, false] {
        for out in [false, true] {
            let mut seed = 0x7337_ba12_817a_c209 ^ ((join as u64) << 8) ^ (out as u64);
            let mut successes = 0;
            let mut actors = [0u32; 16];
            let mut sizes = [0u32; 7];
            let mut below = BigUint::zero();
            let mut above = BigUint::zero();
            let mut exact = 0;
            let mut endpoints = [0; 2];
            for k in 0..256 {
                let mut p = random_pool(&mut seed);
                let m = state(&p);
                let s = p.multi_asset.as_ref().unwrap();
                let roles = [ACTOR, &m.manager, &m.protocol_collector, &s.vault];
                let sender = roles[k % 4].to_owned();
                let recipient = roles[k / 4 % 4].to_owned();
                let i = if k % 3 == 0 {
                    0
                } else {
                    next_random(&mut seed) as usize % s.assets.len()
                };
                let mut e = BptExecution {
                    sender: &sender,
                    recipient: &recipient,
                    ..execution(&p)
                };
                if k / 16 % 2 == 1 {
                    e.block_number += (next_random(&mut seed) % 1_000_000) + 1;
                    e.timestamp += next_random(&mut seed) % YEAR;
                }
                if k / 16 % 3 != 0 {
                    allow(&mut p, &sender, Some(join));
                }
                let current = reclock(&p, e.block_number, e.timestamp).unwrap();
                let s = current.multi_asset.as_ref().unwrap();
                let m = state(&current);
                let w = &s.weights[i].0;
                let b = &s.assets[i].balance.0;
                // Bounds leave room for the 95% fee, the 1% minimum weight
                // and observed wallets. No inverse quote enters generation.
                let cap = match (join, out) {
                    (true, false) => b * 3u8 / 4u8,
                    (true, true) => md(&m.actual_supply.0, w) / 30u8,
                    (false, false) => {
                        (&m.virtual_supply.0 / 12u8).min(md(&m.actual_supply.0, w) / 2u8)
                    }
                    (false, true) => {
                        b * (ONE - current.fee_numerator) / ONE * &m.virtual_supply.0
                            / &m.actual_supply.0
                            / 20u8
                    }
                };
                let n = log_uniform(&mut seed, &cap);
                let q = compare(&p, join, out, i, &n, e).unwrap();
                if out {
                    let x = &q.consumed_in.0;
                    let minimum = exact_in_minimum(&current, join, i, &n, x);
                    if x < &minimum {
                        below = below.max(minimum - x);
                    } else if x > &minimum {
                        above = above.max(x - minimum);
                    } else {
                        exact += 1;
                    }
                    if e.block_number != state(&p).block_number {
                        // The implicit-clock entry point must use the derived
                        // context, even though its source header is still H.
                        let token = s.assets[i].token.as_str();
                        let bpt = p.pool_id.as_str();
                        let (from, to) = if join { (token, bpt) } else { (bpt, token) };
                        let got = production::quote_bpt_exact_out(
                            &current,
                            &Amount(n),
                            from,
                            to,
                            &sender,
                            &recipient,
                        );
                        match_swap(&Ok(q), got, "ExactOut with prior execution_context");
                    }
                }
                actors[k % 16] += 1;
                sizes[s.assets.len() - 2] += 1;
                endpoints[0] += usize::from(*w == BigUint::from(ONE / 100));
                endpoints[1] += usize::from(*w == BigUint::from(97 * (ONE / 100)));
                successes += 1;
            }
            assert!(successes >= 200 && actors.into_iter().all(|n| n >= 10));
            assert!(sizes.into_iter().all(|n| n > 0) && endpoints.into_iter().all(|n| n > 0));
            if out {
                // Fixed-sample extrema in raw input units. These are measured
                // differences between contract paths, never error tolerances.
                let observed = (exact, below.to_u128().unwrap(), above.to_u128().unwrap());
                let bounds = if join {
                    (16, 914_203_205_055_710, 288_188_336_525_572_949_930_686)
                } else {
                    (0, 0, 1_815_843_456_276_037_270_030)
                };
                assert_eq!(observed, bounds);
                eprintln!("join={join} ExactOut successes={successes} minimum_equal={exact} max_shortfall={below} max_excess={above} raw input units");
            } else {
                eprintln!("join={join} ExactIn successes={successes}");
            }
        }
    }
}

fn replay_banks(v: &Value) -> (usize, usize, usize, usize) {
    let mut counts = (0, 0, 0, 0);
    let mut pools = std::collections::BTreeMap::new();
    for bank in v["banks"].as_array().unwrap() {
        let id = bank["id"].as_str().unwrap();
        for row in bank["pools"].as_array().unwrap() {
            let p: Pool = serde_json::from_value(row["pool"].clone()).unwrap();
            assert!(pools
                .insert((id, row["name"].as_str().unwrap()), p)
                .is_none());
        }
    }
    for c in v["cases"].as_array().unwrap() {
        let id = c["id"].as_str().unwrap();
        let pool = |k: &str| &pools[&(c[k].as_str().unwrap(), c["pool_name"].as_str().unwrap())];
        let p = pool("before");
        let after = pool("after");
        let block = state(after).block_number;
        let time = state(after).timestamp;
        let expected = derived(p, after);
        let actor = c["actor"].as_str().unwrap();
        let from = c["token_in"].as_str().unwrap();
        let to = c["token_out"].as_str().unwrap();
        let input: BigUint = c["amount_in"].as_str().unwrap().parse().unwrap();
        let result = if c["operation"] == "token_swap" {
            let idx = |a: &str| {
                p.multi_asset
                    .as_ref()
                    .unwrap()
                    .assets
                    .iter()
                    .position(|t| t.token == a)
                    .unwrap()
            };
            let r = aum::regular(p, &input, idx(from), idx(to), block, time);
            match_swap(
                &r,
                production::quote_at(p, &Amount(input.clone()), from, to, block, time),
                id,
            );
            r
        } else {
            let e = BptExecution {
                sender: actor,
                recipient: actor,
                block_number: block,
                timestamp: time,
            };
            compare_tokens(p, false, &input, from, to, e)
        };
        let native = &c["expected_native"];
        if native["status"] == 0 {
            let code = result.expect_err(id);
            if !native["rejection_reason"].is_null() {
                assert_eq!(native["rejection_reason"], "BAL#356");
                assert_eq!(code, "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED");
            }
            assert_eq!(
                reclock(p, block, time).unwrap(),
                expected,
                "{id} reverted pool"
            );
            counts.3 += 1;
        } else {
            assert_eq!(native["status"], 1);
            let q = result.unwrap_or_else(|code| panic!("{id} {code}"));
            assert_eq!(
                q.consumed_in.to_string(),
                native["actual_amount_in"],
                "{id}"
            );
            assert_eq!(
                q.amount_out.to_string(),
                native["actual_amount_out"],
                "{id}"
            );
            assert_eq!(q.next_pool, expected, "{id}");
            match c["operation"].as_str().unwrap() {
                "bpt_join" => counts.0 += 1,
                "bpt_exit" => counts.1 += 1,
                "token_swap" => counts.2 += 1,
                op => panic!("unknown operation {op}"),
            }
        }
    }
    counts
}

fn amount(v: &Value) -> Amount {
    v.as_str().unwrap().parse().unwrap()
}

// The BPT-only projection deliberately omits the final four observations
// after setCircuitBreakers. Promote the last pre-control observation to the
// breaker profile and read the changing fields from the raw Vault getters.
// This also covers the small successful and large rejected controls joins.
fn restore_circuit_bank(base: &Pool, bank: &Value) -> Pool {
    let mut p = base.clone();
    let raw = &bank["pools"][0]["state"];
    let a = &raw["aum"];
    let data = &mut *p;
    let s = data.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    m.block_hash = raw["header"]["hash"].as_str().unwrap().into();
    m.block_number = u64::from_str_radix(&raw["source_h"].as_str().unwrap()[2..], 16).unwrap();
    m.timestamp = raw["source_clock"].as_u64().unwrap();
    m.last_collection_timestamp = a["params"][1].as_str().unwrap().parse().unwrap();
    m.total_supply = amount(&a["total_supply"]);
    m.actual_supply = amount(&a["actual_supply"]);
    m.pending_aum = amount(&a["pending_aum"]);
    m.virtual_supply = amount(&a["virtual_supply"]);
    m.vault_bpt_cash = amount(&a["bpt_info"][0]);
    m.bpt.as_mut().unwrap().bpt_last_change_block =
        a["bpt_info"][2].as_str().unwrap().parse().unwrap();
    m.vault_bpt_actual_balance = amount(&bank["bpt_wallets"][0]["balances"][&s.vault]);
    m.manager_bpt_balance = amount(&a["manager_bpt"]);
    m.protocol_collector_bpt_balance = amount(&a["collector_bpt"]);
    for (i, info) in m.token_info.iter_mut().enumerate() {
        let t = &raw["token_states"][i];
        info.cash = amount(&t["info"][0]);
        info.managed = amount(&t["info"][1]);
        info.last_change_block = t["info"][2].as_str().unwrap().parse().unwrap();
        info.vault_actual_balance = amount(&t["wallet_balances"][&s.vault]);
        s.assets[i].balance = amount(&raw["registration"][1][i + 1]);
    }
    data.reserve0 = s.assets[0].balance.clone();
    data.reserve1 = s.assets[1].balance.clone();
    let entry = bank["control_storage"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["address"] == p.pool_id && t["kind"] == "circuit" && t["token"] == p.token0)
        .unwrap();
    let word = BigUint::parse_bytes(&entry["value"].as_str().unwrap().as_bytes()[2..], 16).unwrap();
    breaker::install(&mut p, 0, word);
    p
}

#[test]
fn fixture_bpt_native_projected_and_wire() {
    let raw = fixture("managed-v2-bpt.json");
    let mut pools = fixture("managed-v2-bpt-pools.json");
    assert_eq!(
        raw["authority"],
        "independent-local-original-managed-v2-bpt"
    );
    assert!(raw["cases"] == pools["cases"]);
    let banks = pools["banks"].as_array_mut().unwrap();
    assert_eq!(banks.len(), 145);
    assert_eq!(raw["banks"].as_array().unwrap().len(), banks.len());
    let base: Pool = serde_json::from_value(
        banks.iter().find(|b| b["id"] == "controls/B24").unwrap()["pools"][0]["pool"].clone(),
    )
    .unwrap();
    let mut restored = 0;
    for (bank, src) in banks.iter_mut().zip(raw["banks"].as_array().unwrap()) {
        assert_eq!(bank["id"], src["id"]);
        let rows = bank["pools"].as_array_mut().unwrap();
        if !rows.iter().any(|r| r["name"] == "A") {
            rows.push(serde_json::json!({"name":"A","pool":restore_circuit_bank(&base,src)}));
            restored += 1;
        }
        assert_eq!(rows.len(), src["pools"].as_array().unwrap().len());
        for row in rows {
            let p: Pool = serde_json::from_value(row["pool"].clone()).unwrap();
            let r = &src["pools"]
                .as_array()
                .unwrap()
                .iter()
                .find(|x| x["name"] == row["name"])
                .unwrap()["state"];
            let current = reclock(&p, state(&p).block_number, state(&p).timestamp).unwrap();
            let s = current.multi_asset.as_ref().unwrap();
            let m = state(&current);
            assert_eq!(m.actual_supply, amount(&r["aum"]["actual_supply"]));
            assert_eq!(m.pending_aum, amount(&r["aum"]["pending_aum"]));
            assert_eq!(current.fee_numerator.to_string(), r["fee"]);
            assert_eq!(serde_json::to_value(&s.weights).unwrap(), r["weights"]);
            for (i, a) in s.assets.iter().enumerate() {
                assert_eq!(a.scaling, amount(&r["scales"][i]));
                assert_eq!(a.balance, amount(&r["registration"][1][i + 1]));
                assert_eq!(
                    m.token_info[i].cash,
                    amount(&r["token_states"][i]["info"][0])
                );
            }
        }
    }
    assert_eq!(restored, 4);
    assert_eq!(replay_banks(&pools), (48, 51, 2, 15));
    let wire = fixture("managed-v2-bpt-wire.json");
    let p: Pool = serde_json::from_value(wire["snapshot"]["pools"][0].clone()).unwrap();
    let e = execution(&p);
    let expected = derived(&p, &p);
    assert_eq!(reclock(&p, e.block_number, e.timestamp).unwrap(), expected);
    assert_eq!(
        production::reclock(&p, e.block_number, e.timestamp).unwrap(),
        expected
    );
    compare(&p, true, false, 0, &BigUint::from(ONE), e).unwrap();
}

#[test]
fn fixture_bpt_exact_out_continuous() {
    let fixture: Value =
        serde_json::from_str(include_str!("fixtures/managed_v2_bpt_exact_out.json")).unwrap();
    let mut counts = (0, 0);
    for scenario in fixture["scenarios"].as_array().unwrap() {
        let mut p: Pool = serde_json::from_value(scenario["source"].clone()).unwrap();
        let actor = scenario["actor"].as_str().unwrap();
        for c in scenario["cases"].as_array().unwrap() {
            let e = BptExecution {
                sender: actor,
                recipient: actor,
                block_number: c["execution_block"].as_u64().unwrap(),
                timestamp: c["execution_timestamp"].as_u64().unwrap(),
            };
            let i = c["index_in"].as_i64().unwrap();
            let j = c["index_out"].as_i64().unwrap();
            let result = compare(
                &p,
                j < 0,
                true,
                i.max(j) as usize,
                &amount(&c["target"]).0,
                e,
            );
            p = if c["status"] == 0 {
                assert_eq!(result.unwrap_err(), "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED");
                counts.1 += 1;
                reclock(&p, e.block_number, e.timestamp).unwrap()
            } else {
                let q = result.unwrap();
                assert_eq!(q.consumed_in.to_string(), c["raw_in"]);
                counts.0 += 1;
                q.next_pool
            };
            assert_eq!(p, serde_json::from_value(c["after"].clone()).unwrap());
        }
    }
    assert_eq!(counts, (6, 1));
}

// Validation of the public standalone kernels precedes any Pool-level
// preconditions. They accept raw amounts and also expose pre-downscale
// execution amounts to the breaker adapter.
fn kernel_reference(p: &Pool, join: bool, input: &BigUint) -> Result<(BigUint, BigUint), String> {
    let s = p.multi_asset.as_ref().unwrap();
    let m = state(p);
    let a = &s.assets[0];
    let w = &s.weights[0].0;
    if input.bits() > 256 {
        return Err("MANAGED_V2_BPT_UINT256_OVERFLOW".into());
    }
    if input.is_zero() {
        return Err("ZERO_INPUT".into());
    }
    if *w < BigUint::from(ONE / 100)
        || *w > BigUint::from(ONE)
        || p.fee_numerator > ONE
        || m.actual_supply.0.is_zero()
    {
        return Err("MANAGED_V2_BPT_PARAMETERS".into());
    }
    let scaling = a.scaling.to_string();
    if !(19..=37).contains(&scaling.len())
        || !scaling.starts_with('1')
        || !scaling[1..].bytes().all(|c| c == b'0')
    {
        return Err("MANAGED_V2_BPT_SCALING".into());
    }
    if a.balance.0.bits() > 112 {
        return Err("MANAGED_V2_BPT_VAULT_UINT112".into());
    }
    let q = price(p, join, false, 0, input)?;
    Ok((q.output, q.scaled))
}

fn compare_kernel(p: &Pool, join: bool, n: &BigUint) -> Result<BigUint, String> {
    use xone_protocol_math::managed_v2_bpt as math;
    let expected = kernel_reference(p, join, n);
    let s = p.multi_asset.as_ref().unwrap();
    let m = state(p);
    let info = &m.token_info[0];
    let args = math::BptSwapInputs {
        cash: &info.cash.0,
        managed: &info.managed.0,
        weight: &s.weights[0].0,
        scaling: &s.assets[0].scaling.0,
        fee: &BigUint::from(p.fee_numerator),
        actual_supply: &m.actual_supply.0,
    };
    let calc = if join {
        math::calculate_join_exact_in(args, n).map(|q| (q.amount_out, q.gross_input_scaled))
    } else {
        math::calculate_exit_exact_in(args, n).map(|q| (q.amount_out, q.scaled_amount_out))
    };
    assert_eq!(
        calc.map_err(|e| e.0),
        expected,
        "callback join={join} input={n}"
    );
    let settled = expected.and_then(|(output, _)| {
        if join && (&s.assets[0].balance.0 + n).bits() > 112 {
            Err("MANAGED_V2_BPT_VAULT_UINT112".into())
        } else if !join && output > info.cash.0 {
            Err("MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH".into())
        } else {
            Ok(output)
        }
    });
    let got = if join {
        math::quote_join_exact_in(args, n)
    } else {
        math::quote_exit_exact_in(args, n)
    };
    assert_eq!(
        got.map_err(|e| e.0),
        settled,
        "settle join={join} input={n}"
    );
    settled
}

#[test]
fn random_raw_bpt_kernel_controls_and_single_faults() {
    let mut seed = 0x3377_9c03_d9fd_81ae;
    let mut counts = std::collections::BTreeMap::new();
    for k in 0..12 {
        let p = random_pool(&mut seed);
        let key = state(&p).actual_supply.clone();
        let mut rejected = |got: String, code: &str| {
            assert_eq!(got, code);
            counts
                .entry(got)
                .or_insert_with(std::collections::BTreeSet::new)
                .insert(key.0.clone());
        };
        let supply = &key.0;
        let exit = md(supply, &p.multi_asset.as_ref().unwrap().weights[0].0) / 10u8;
        for (join, n) in [(true, &p.reserve0.0 / 100u8), (false, exit.clone())] {
            compare_kernel(&p, join, &n).unwrap();
            rejected(
                compare_kernel(&p, join, &BigUint::zero()).unwrap_err(),
                "ZERO_INPUT",
            );
            rejected(
                compare_kernel(&p, join, &(BigUint::one() << 256usize)).unwrap_err(),
                "MANAGED_V2_BPT_UINT256_OVERFLOW",
            );
            let mut invalid = |code: &str, mutate: fn(&mut Pool)| {
                let mut bad = p.clone();
                mutate(&mut bad);
                rejected(compare_kernel(&bad, join, &n).unwrap_err(), code);
            };
            invalid("MANAGED_V2_BPT_PARAMETERS", |q| q.fee_numerator = ONE + 1);
            invalid("MANAGED_V2_BPT_PARAMETERS", |q| {
                state_mut(q).actual_supply = Amount::zero()
            });
            invalid("MANAGED_V2_BPT_PARAMETERS", |q| {
                q.multi_asset.as_mut().unwrap().weights[0].0 = (ONE / 100 - 1).into()
            });
            invalid("MANAGED_V2_BPT_SCALING", |q| {
                q.multi_asset.as_mut().unwrap().assets[0].scaling.0 += 1u8
            });
            invalid("INSUFFICIENT_LIQUIDITY", |q| {
                let s = q.multi_asset.as_mut().unwrap();
                let info = &mut s.managed_v2.as_mut().unwrap().token_info[0];
                info.cash = Amount::zero();
                info.managed = Amount::zero();
                s.assets[0].balance = Amount::zero();
            });
            invalid("MANAGED_V2_BPT_VAULT_UINT112", |q| {
                let s = q.multi_asset.as_mut().unwrap();
                let info = &mut s.managed_v2.as_mut().unwrap().token_info[0];
                info.cash.0 = BigUint::one() << 112usize;
                s.assets[0].balance.0 = &info.cash.0 + &info.managed.0;
            });
        }
        let mut scarce = p.clone();
        let info = &mut state_mut(&mut scarce).token_info[0];
        info.managed = p.reserve0.clone();
        info.cash = Amount::zero();
        rejected(
            compare_kernel(&scarce, false, &exit).unwrap_err(),
            "MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH",
        );
        rejected(
            compare_kernel(&p, false, &(supply + 1u8)).unwrap_err(),
            "MANAGED_V2_BPT_UNDERFLOW",
        );
        // Ratio is rounded up. Check the last accepted ratio in the callback
        // independently of any cash constraint encountered during settlement.
        let last = up(&(supply * (3 * (ONE / 10) + 1)), &BigUint::from(ONE)) - 1u8;
        let mut liquid = p.clone();
        let info = &mut state_mut(&mut liquid).token_info[0];
        info.cash = p.reserve0.clone();
        info.managed = Amount::zero();
        compare_kernel(&liquid, false, &last).unwrap();
        rejected(
            compare_kernel(&liquid, false, &(&last + 1u8)).unwrap_err(),
            "MANAGED_V2_BPT_MIN_INVARIANT_RATIO",
        );
        let overflow = (BigUint::one() << 112usize) - &p.reserve0.0;
        rejected(
            compare_kernel(&p, true, &overflow).unwrap_err(),
            "MANAGED_V2_BPT_VAULT_UINT112",
        );
        assert_eq!(counts.values().next().unwrap().len(), k + 1);
    }
    assert_eq!(counts.len(), 9);
    assert!(counts.values().all(|s| s.len() >= 10));
}

#[test]
fn random_full_pool_single_fault_rejections() {
    let mut seed = 0x173b_fec1_2451_ee90;
    let mut counts = std::collections::BTreeMap::new();
    for k in 0..12 {
        let mut p = random_pool(&mut seed);
        // No pending mint in this group: a zero observed wallet stays empty.
        let m = state_mut(&mut p);
        m.last_collection_timestamp = m.timestamp as u32;
        m.pending_aum = Amount::zero();
        m.actual_supply = m.virtual_supply.clone();
        let m = state(&p);
        let s = p.multi_asset.as_ref().unwrap();
        let e = execution(&p);
        let v = &m.virtual_supply.0;
        let join = &p.reserve0.0 / 1000u16;
        let exit = v / 1000u16;
        let unit = BigUint::one();
        let mut rejected = |got: String, code: &str| {
            assert_eq!(got, code, "sample {k}");
            counts
                .entry(got)
                .or_insert_with(std::collections::BTreeSet::new)
                .insert(v.clone());
        };
        let quote = |q: &Pool, n: &BigUint| compare(q, true, false, 0, n, e);
        quote(&p, &join).unwrap();
        compare(&p, false, false, 0, &exit, e).unwrap();
        let mut change = |code: &str, edit: fn(&mut Pool)| {
            let mut bad = p.clone();
            edit(&mut bad);
            rejected(quote(&bad, &join).unwrap_err(), code);
        };
        change("MANAGED_V2_BPT_PROFILE", |q| {
            q.protocol = xone_domain::managed_v2_schedule::PROTOCOL.into();
            q.adapter_version = xone_domain::managed_v2_schedule::ADAPTER_VERSION.into();
            state_mut(q).bpt = None;
        });
        change("MANAGED_V2_BPT_SWAPS_OR_JOIN_EXIT_DISABLED", |q| {
            let m = state_mut(q);
            m.swaps_enabled = false;
            m.schedule.as_mut().unwrap().pool_state_word.0 ^= BigUint::one() << 252usize;
        });
        change("MANAGED_V2_BPT_SWAPS_OR_JOIN_EXIT_DISABLED", |q| {
            let m = state_mut(q);
            m.bpt.as_mut().unwrap().join_exit_enabled = false;
            m.schedule.as_mut().unwrap().pool_state_word.0 ^= BigUint::one() << 255usize;
        });
        change("MANAGED_V2_PAUSED", |q| state_mut(q).vault_paused = true);
        change("MANAGED_V2_PAUSED", |q| state_mut(q).paused = true);
        change("MANAGED_V2_UINT256_OVERFLOW", |q| {
            state_mut(q).token_info[0].vault_actual_balance.0 = (BigUint::one() << 256usize) - 1u8
        });
        for (membership, code) in [
            (None, "MANAGED_V2_BPT_MEMBER_UNKNOWN"),
            (Some(false), "MANAGED_V2_BPT_ADDRESS_NOT_ALLOWLISTED"),
        ] {
            let mut listed = p.clone();
            allow(&mut listed, ACTOR, membership);
            rejected(quote(&listed, &join).unwrap_err(), code);
            compare(&listed, false, false, 0, &exit, e).unwrap();
        }
        let vault = s.vault.as_str();
        for (who, code) in [
            (ZERO, "MANAGED_V2_BPT_ZERO_FUNDS_ADDRESS"),
            ("0x01", "POOL_ADDRESS_NOT_CANONICAL"),
        ] {
            for funds in [
                BptExecution { sender: who, ..e },
                BptExecution {
                    recipient: who,
                    ..e
                },
            ] {
                rejected(compare(&p, true, false, 0, &join, funds).unwrap_err(), code);
            }
        }
        rejected(
            compare_tokens(&p, false, &join, &p.token0, &p.token1, e).unwrap_err(),
            "MANAGED_V2_BPT_PAIR",
        );
        rejected(
            compare_tokens(&p, false, &join, vault, &p.pool_id, e).unwrap_err(),
            "MANAGED_V2_BPT_UNDERLYING_TOKEN",
        );
        for direction in [true, false] {
            rejected(
                compare(&p, direction, false, 0, &BigUint::zero(), e).unwrap_err(),
                "ZERO_INPUT",
            );
            rejected(
                compare(&p, direction, true, 0, &BigUint::zero(), e).unwrap_err(),
                "EXACT_OUT_ZERO_OUTPUT",
            );
        }
        rejected(
            quote(&p, &(BigUint::one() << 256usize)).unwrap_err(),
            "MANAGED_V2_BPT_UINT256_OVERFLOW",
        );
        rejected(
            quote(&p, &((BigUint::one() << 112usize) - &p.reserve0.0)).unwrap_err(),
            "MANAGED_V2_BPT_VAULT_UINT112",
        );
        rejected(
            compare(&p, true, true, 0, &(v * 2u8 + 1u8), e).unwrap_err(),
            "MANAGED_V2_BPT_MAX_INVARIANT_RATIO",
        );
        rejected(
            compare(&p, false, false, 0, &(v / 2u8), e).unwrap_err(),
            "MANAGED_V2_BPT_MIN_INVARIANT_RATIO",
        );
        rejected(
            compare(&p, false, true, 0, &(&p.reserve0.0 + 1u8), e).unwrap_err(),
            "MANAGED_V2_BPT_UNDERFLOW",
        );
        rejected(
            compare(&p, false, false, 0, &(v + 1u8), e).unwrap_err(),
            "MANAGED_V2_BPT_UNDERFLOW",
        );

        let mut scarce = p.clone();
        let info = &mut state_mut(&mut scarce).token_info[0];
        info.managed = p.reserve0.clone();
        info.cash = Amount::zero();
        rejected(
            compare(&scarce, false, true, 0, &unit, e).unwrap_err(),
            "MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH",
        );
        let mut empty = p.clone();
        state_mut(&mut empty).manager_bpt_balance = Amount::zero();
        rejected(
            compare(
                &empty,
                false,
                false,
                0,
                &exit,
                BptExecution {
                    sender: &m.manager,
                    ..e
                },
            )
            .unwrap_err(),
            "MANAGED_V2_BPT_INSUFFICIENT_BALANCE",
        );
        // One less unit of free wallet space invalidates a Vault self-transfer.
        let self_sender = BptExecution { sender: vault, ..e };
        let mut tight = p.clone();
        state_mut(&mut tight).vault_bpt_actual_balance.0 = &m.vault_bpt_cash.0 + &exit - 1u8;
        compare(&tight, false, false, 0, &(&exit - 1u8), self_sender).unwrap();
        rejected(
            compare(&tight, false, false, 0, &exit, self_sender).unwrap_err(),
            "MANAGED_V2_ACTUAL_BPT_BALANCE",
        );
        let mut tight = p.clone();
        state_mut(&mut tight).token_info[0].vault_actual_balance.0 =
            &m.token_info[0].cash.0 + &join - 1u8;
        compare(&tight, true, false, 0, &(&join - 1u8), self_sender).unwrap();
        rejected(
            compare(&tight, true, false, 0, &join, self_sender).unwrap_err(),
            "MANAGED_V2_ACTUAL_TOKEN_BALANCE",
        );
        let mut tight = p.clone();
        let tm = state_mut(&mut tight);
        tm.manager_bpt_balance.0 = &tm.total_supply.0
            - &tm.vault_bpt_actual_balance.0
            - &tm.protocol_collector_bpt_balance.0
            - &exit
            + 1u8;
        compare(&tight, false, false, 0, &(&exit - 1u8), e).unwrap();
        rejected(
            compare(&tight, false, false, 0, &exit, e).unwrap_err(),
            "MANAGED_V2_WALLET_SUPPLY",
        );
        let mut locked = p.clone();
        let lm = state_mut(&mut locked);
        lm.virtual_supply.0 = BigUint::from(1_000_100u64);
        lm.actual_supply = lm.virtual_supply.clone();
        lm.total_supply.0 = &lm.virtual_supply.0 + &lm.vault_bpt_cash.0;
        lm.vault_bpt_actual_balance = lm.vault_bpt_cash.clone();
        lm.manager_bpt_balance = Amount::zero();
        lm.protocol_collector_bpt_balance = Amount::zero();
        compare(&locked, false, false, 0, &100u8.into(), e).unwrap();
        rejected(
            compare(&locked, false, false, 0, &101u8.into(), e).unwrap_err(),
            "MANAGED_V2_BPT_SOURCE_FIELDS",
        );
    }
    assert_eq!(counts.len(), 23, "{:?}", counts.keys());
    assert!(counts.values().all(|s| s.len() >= 10));
    // The public BPT profiles require the state and a schedule, positive
    // supply/weights/scaling, and fees <= 95%. Therefore missing-state and
    // zero-divisor branches cannot be reached through admitted BPT calls.
}
