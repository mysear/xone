//! Fixed-seed, contract-shaped differential tests for the V2 families.
//!
//! The reference code in this file is deliberately written in a different
//! shape from `src/`.  It follows the Solidity operation order from
//! `integration/tools/reference/v2-complete/`,
//! `integration/tools/reference/velodrome-v2/Pool.sol`, and the checked
//! fixtures in `dex-router/test/contracts/`.  No production quote or helper is
//! used to calculate a reference value.

use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde_json::json;
use xone_domain::v2_swap::V2SwapState;
use xone_domain::{v2_swap, Amount, Pool};
use xone_protocol_math::{exact_out, quote_exact_in};

type N = BigUint;

const U256: u64 = 256;
const WAD: u64 = 1_000_000_000_000_000_000;
const UNISWAP_FACTORY: &str = v2_swap::FACTORY_CODE_SHA256;
const PANCAKE_FACTORY: &str = v2_swap::PANCAKE_FACTORY_CODE_SHA256;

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
        (r, x % n)
    }
    fn range(self, lo: u64, hi: u64) -> (Self, u64) {
        let (r, x) = self.next();
        (r, lo + x % (hi - lo + 1))
    }
}

fn amount(n: N) -> Amount {
    Amount::checked(n).unwrap()
}
fn addr(n: u8) -> String {
    format!("0x{:040x}", n)
}
fn digest(n: u8) -> String {
    format!("{:064x}", n)
}

fn generic_pool(protocol: &str, fee: u64, denominator: u64, r0: N, r1: N) -> Pool {
    let adapter = match protocol {
        "uniswap-v2" => "uniswap-v2/1",
        "sushiswap-v2" => "sushiswap-v2/core-1",
        "pancake-v1" => "pancake-v1/core-1",
        "pancake-v2" => "pancake-v2/core-1",
        _ => panic!("unsupported generic profile"),
    };
    serde_json::from_value(json!({
        "chain_key":"evm:31337", "pool_id":addr(3), "protocol":protocol,
        "token0":addr(1), "token1":addr(2), "reserve0":r0.to_string(),
        "reserve1":r1.to_string(), "fee_numerator":fee, "fee_denominator":denominator,
        "adapter_version":adapter, "token_behavior":"standard",
        "v2":{"factory":addr(4),"code_sha256":digest(5)}
    }))
    .unwrap()
}

fn complete_pool(
    r0: N,
    r1: N,
    raw0: N,
    raw1: N,
    last: u32,
    p0: N,
    p1: N,
    bank_time: u64,
    pancake: bool,
) -> Pool {
    let (_factory, factory_code, pair_code, adapter, protocol) = if pancake {
        (
            addr(4),
            PANCAKE_FACTORY,
            v2_swap::PANCAKE_PAIR_CODE_SHA256,
            "pancake-v2/core-1",
            "pancake-v2",
        )
    } else {
        (
            addr(4),
            UNISWAP_FACTORY,
            v2_swap::PAIR_CODE_SHA256,
            v2_swap::ADAPTER,
            v2_swap::PROFILE,
        )
    };
    serde_json::from_value(json!({
        "chain_key":if pancake {"evm:56"} else {"evm:31337"}, "pool_id":addr(3), "protocol":protocol,
        "token0":addr(1), "token1":addr(2), "reserve0":r0.to_string(),
        "reserve1":r1.to_string(), "fee_numerator":if pancake {25} else {3},
        "fee_denominator":if pancake {10000} else {1000}, "adapter_version":adapter,
        "token_behavior":"standard", "v2":{"factory":if pancake {v2_swap::PANCAKE_FACTORY.to_string()} else {addr(4)},
        "code_sha256":pair_code, "swap":{"raw_balance0":raw0.to_string(),
        "raw_balance1":raw1.to_string(), "block_timestamp_last":last,
        "price0_cumulative_last":p0.to_string(), "price1_cumulative_last":p1.to_string(),
        "unlocked":true, "factory_code_sha256":factory_code, "bank_block_number":7,
        "bank_block_hash":format!("0x{}", "ab".repeat(32)), "bank_unix_timestamp":bank_time}}}
    ))
    .unwrap()
}

fn aero_pool(
    protocol: &str,
    r0: N,
    r1: N,
    d0: u32,
    d1: u32,
    fee: u64,
    raw: Option<[N; 2]>,
) -> Pool {
    let velo = protocol.starts_with("velodrome");
    let adapter = if velo {
        format!("{protocol}/b3065d8b-1")
    } else {
        format!("{protocol}/pool-1")
    };
    let raw_fields = raw
        .map(|[a, b]| json!({"raw_balance0":a.to_string(),"raw_balance1":b.to_string()}))
        .unwrap_or(json!({}));
    serde_json::from_value(json!({
        "chain_key":if velo {"evm:10"} else {"evm:8453"}, "pool_id":addr(3),
        "protocol":protocol, "token0":addr(1), "token1":addr(2),
        "reserve0":r0.to_string(), "reserve1":r1.to_string(),
        "fee_numerator":fee, "fee_denominator":10000, "adapter_version":adapter,
        "token_behavior":"standard", "stable":{"code_sha256":digest(1),
        "rate0":N::from(10u8).pow(d0).to_string(), "rate1":N::from(10u8).pow(d1).to_string(),
        "amplification":"0", "admin_fee":0, "max_iterations":255,
        "factory":addr(4), "factory_code_sha256":digest(2), "implementation":"",
        "implementation_code_sha256":"", "vault":"", "vault_code_sha256":"", "pool_id":"",
        "raw_balance0":raw_fields["raw_balance0"].clone(), "raw_balance1":raw_fields["raw_balance1"].clone()}}
    )).unwrap()
}

fn cp_in(rin: &N, rout: &N, input: &N, fee: u64, den: u64) -> Result<(N, N, N), String> {
    if input.is_zero() {
        return Err("ZERO_INPUT".into());
    }
    let net = input * (den - fee);
    let out = (&net * rout) / (rin * den + &net);
    if out.is_zero() || out >= *rout {
        return Err("INSUFFICIENT_OUTPUT".into());
    }
    Ok((out.clone(), rin + input, rout - out))
}

fn log_amount(r: Rng, reserve: &N) -> (Rng, N) {
    let max_bits = reserve.bits().saturating_add(4).min(255);
    let (r, bit) = r.range(0, max_bits);
    let (r, multiplier) = r.range(1, 999);
    let mut value = (N::one() << bit) * multiplier / 100u64;
    if value.is_zero() {
        value = N::one();
    }
    (r, value)
}

fn log_target(r: Rng, reserve_out: &N) -> (Rng, N) {
    if reserve_out <= &N::one() {
        return (r, N::one());
    }
    let (r, bit) = r.range(0, reserve_out.bits().saturating_sub(1).min(255));
    let (r, multiplier) = r.range(1, 999);
    let mut target = (N::one() << bit) * multiplier / 100u64;
    if target.is_zero() {
        target = N::one();
    }
    if target >= *reserve_out {
        target = reserve_out - 1u8;
    }
    (r, target)
}

fn cp_out(
    rin: &N,
    rout: &N,
    output: &N,
    fee: u64,
    den: u64,
    pancake_round_up: bool,
) -> Result<(N, N, N), String> {
    if output.is_zero() {
        return Err("EXACT_OUT_ZERO_OUTPUT".into());
    }
    if rin.is_zero() || output >= rout {
        return Err("EXACT_OUT_LIQUIDITY_BOUND".into());
    }
    let n = rin * output * den;
    let d = (rout - output) * (den - fee);
    if n.bits() > U256 || d.bits() > U256 {
        return Err("EXACT_OUT_UINT256_OVERFLOW".into());
    }
    let gross = if pancake_round_up {
        n / d + N::one()
    } else {
        (n + &d - 1u8) / d
    };
    Ok((gross.clone(), rin + &gross, rout - output))
}

fn cp_reference(pool: &Pool, input: &N, zero: bool) -> Result<(N, Pool), String> {
    let (rin, rout) = if zero {
        (&pool.reserve0.0, &pool.reserve1.0)
    } else {
        (&pool.reserve1.0, &pool.reserve0.0)
    };
    if rin.bits() > 112 || rout.bits() > 112 || (rin + input).bits() > 112 {
        return Err("V2_RESERVE_OVERFLOW".into());
    }
    let after_fee = input * (pool.fee_denominator - pool.fee_numerator);
    let numerator = &after_fee * rout;
    let divisor = rin * pool.fee_denominator + &after_fee;
    if after_fee.bits() > 256 || numerator.bits() > 256 || divisor.bits() > 256 {
        return Err("V2_INTERMEDIATE_OVERFLOW".into());
    }
    let (out, ni, no) = cp_in(rin, rout, input, pool.fee_numerator, pool.fee_denominator)?;
    let mut next = pool.clone();
    if zero {
        next.reserve0 = amount(ni);
        next.reserve1 = amount(no);
    } else {
        next.reserve1 = amount(ni);
        next.reserve0 = amount(no);
    }
    Ok((out, next))
}

fn cp_out_reference(pool: &Pool, output: &N, zero: bool) -> Result<(N, Pool), String> {
    let (rin, rout) = if zero {
        (&pool.reserve0.0, &pool.reserve1.0)
    } else {
        (&pool.reserve1.0, &pool.reserve0.0)
    };
    let (gross, ni, no) = cp_out(
        rin,
        rout,
        output,
        pool.fee_numerator,
        pool.fee_denominator,
        matches!(pool.protocol.as_str(), "pancake-v1" | "pancake-v2"),
    )?;
    if ni.bits() > 112 || no.bits() > 112 {
        return Err("V2_RESERVE_OVERFLOW".into());
    }
    let mut next = pool.clone();
    if zero {
        next.reserve0 = amount(ni);
        next.reserve1 = amount(no);
    } else {
        next.reserve1 = amount(ni);
        next.reserve0 = amount(no);
    }
    Ok((gross, next))
}

fn v2_state_reference(
    pool: &Pool,
    input: &N,
    zero: bool,
    timestamp: u64,
) -> Result<(N, Pool), String> {
    if input.is_zero() {
        return Err("V2_SWAP_INPUT_REQUIRED".into());
    }
    let s = pool
        .v2
        .as_ref()
        .and_then(|v| v.swap.as_ref())
        .ok_or("V2_SWAP_STATE_REQUIRED")?;
    let (out, _ni, _no) = cp_in(
        if zero {
            &pool.reserve0.0
        } else {
            &pool.reserve1.0
        },
        if zero {
            &pool.reserve1.0
        } else {
            &pool.reserve0.0
        },
        input,
        if s.factory_code_sha256 == PANCAKE_FACTORY {
            25
        } else {
            3
        },
        if s.factory_code_sha256 == PANCAKE_FACTORY {
            10000
        } else {
            1000
        },
    )?;
    let mut next = pool.clone();
    let (balance0, balance1) = if zero {
        (&s.raw_balance0.0 + input, &s.raw_balance1.0 - &out)
    } else {
        (&s.raw_balance0.0 - &out, &s.raw_balance1.0 + input)
    };
    if balance0.bits() > 112 || balance1.bits() > 112 {
        return Err("V2_SWAP_RESERVE_OVERFLOW".into());
    }
    next.reserve0 = amount(balance0);
    next.reserve1 = amount(balance1);
    let nr0 = next.reserve0.clone();
    let nr1 = next.reserve1.clone();
    let state = next.v2.as_mut().unwrap().swap.as_mut().unwrap();
    state.raw_balance0 = nr0;
    state.raw_balance1 = nr1;
    let elapsed = (timestamp as u32).wrapping_sub(s.block_timestamp_last);
    if elapsed != 0 && !pool.reserve0.0.is_zero() && !pool.reserve1.0.is_zero() {
        let m = N::one() << 256usize;
        state.price0_cumulative_last = amount(
            (&s.price0_cumulative_last.0
                + ((&pool.reserve1.0 << 112usize) / &pool.reserve0.0) * elapsed)
                % &m,
        );
        state.price1_cumulative_last = amount(
            (&s.price1_cumulative_last.0
                + ((&pool.reserve0.0 << 112usize) / &pool.reserve1.0) * elapsed)
                % &m,
        );
    }
    state.block_timestamp_last = timestamp as u32;
    Ok((out, next))
}

fn v2_out_reference(
    pool: &Pool,
    output: &N,
    zero: bool,
    timestamp: u64,
) -> Result<(N, Pool), String> {
    let s = pool
        .v2
        .as_ref()
        .and_then(|v| v.swap.as_ref())
        .ok_or("V2_SWAP_STATE_REQUIRED")?;
    let (fee, scale) = if s.factory_code_sha256 == PANCAKE_FACTORY {
        (25u64, 10_000u64)
    } else {
        (3u64, 1_000u64)
    };
    let (rin, rout) = if zero {
        (&pool.reserve0.0, &pool.reserve1.0)
    } else {
        (&pool.reserve1.0, &pool.reserve0.0)
    };
    if output.is_zero() || output >= rout {
        return Err("EXACT_OUT_LIQUIDITY_BOUND".into());
    }
    // Router02 computes this amount from stored reserves. Pair.swap then
    // settles it against observed balances, including donations.
    let numerator = rin * output * scale;
    let denominator = (rout - output) * (scale - fee);
    let gross = numerator / denominator + N::one();
    let (b0, b1) = if zero {
        (&s.raw_balance0.0 + &gross, &s.raw_balance1.0 - output)
    } else {
        (&s.raw_balance0.0 - output, &s.raw_balance1.0 + &gross)
    };
    let mut next = pool.clone();
    next.reserve0 = amount(b0);
    next.reserve1 = amount(b1);
    let nr0 = next.reserve0.clone();
    let nr1 = next.reserve1.clone();
    let state = next.v2.as_mut().unwrap().swap.as_mut().unwrap();
    state.raw_balance0 = nr0;
    state.raw_balance1 = nr1;
    let elapsed = (timestamp as u32).wrapping_sub(s.block_timestamp_last);
    if elapsed != 0 && !pool.reserve0.0.is_zero() && !pool.reserve1.0.is_zero() {
        let m = N::one() << 256usize;
        state.price0_cumulative_last = amount(
            (&s.price0_cumulative_last.0
                + ((&pool.reserve1.0 << 112usize) / &pool.reserve0.0) * elapsed)
                % &m,
        );
        state.price1_cumulative_last = amount(
            (&s.price1_cumulative_last.0
                + ((&pool.reserve0.0 << 112usize) / &pool.reserve1.0) * elapsed)
                % &m,
        );
    }
    state.block_timestamp_last = timestamp as u32;
    Ok((gross, next))
}

#[derive(Debug)]
struct SettleExpected {
    reserve0: N,
    reserve1: N,
    state: V2SwapState,
    amount0_in: N,
    amount1_in: N,
}

fn settle_reference(
    reserves: [&Amount; 2],
    source: &V2SwapState,
    outputs: [&Amount; 2],
    balances_after: [&Amount; 2],
    timestamp: u64,
) -> Result<SettleExpected, String> {
    source.validate().map_err(|e| e.0)?;
    if reserves.iter().any(|a| a.0.bits() > 112) {
        return Err("V2_SWAP_RESERVE_WIDTH".into());
    }
    if timestamp < source.bank_unix_timestamp || timestamp.checked_mul(1000).is_none() {
        return Err("V2_SWAP_EXECUTION_TIME".into());
    }
    for a in outputs.iter().chain(balances_after.iter()) {
        if a.0.bits() > 256 {
            return Err("V2_SWAP_UINT256_OVERFLOW".into());
        }
    }
    if outputs[0].0.is_zero() && outputs[1].0.is_zero() {
        return Err("V2_SWAP_OUTPUT_REQUIRED".into());
    }
    if outputs[0].0 >= reserves[0].0 || outputs[1].0 >= reserves[1].0 {
        return Err("V2_SWAP_INSUFFICIENT_LIQUIDITY".into());
    }
    let expected0 = &reserves[0].0 - &outputs[0].0;
    let expected1 = &reserves[1].0 - &outputs[1].0;
    let in0 = if balances_after[0].0 > expected0 {
        &balances_after[0].0 - &expected0
    } else {
        N::zero()
    };
    let in1 = if balances_after[1].0 > expected1 {
        &balances_after[1].0 - &expected1
    } else {
        N::zero()
    };
    if in0.is_zero() && in1.is_zero() {
        return Err("V2_SWAP_INPUT_REQUIRED".into());
    }
    let (fee, scale) = source.swap_fee().map_err(|e| e.0)?;
    let scale_n = N::from(scale);
    let fee_n = N::from(fee);
    if balances_after
        .iter()
        .any(|a| (&a.0 * &scale_n).bits() > 256)
        || in0.bits() > 256
        || in1.bits() > 256
        || (&reserves[0].0 * &reserves[1].0 * &scale_n * &scale_n).bits() > 256
    {
        return Err("V2_SWAP_UINT256_OVERFLOW".into());
    }
    let adjusted0 = &balances_after[0].0 * &scale_n - &in0 * &fee_n;
    let adjusted1 = &balances_after[1].0 * &scale_n - &in1 * &fee_n;
    let target = &reserves[0].0 * &reserves[1].0 * &scale_n * &scale_n;
    if &adjusted0 * &adjusted1 < target {
        return Err("V2_SWAP_INVARIANT".into());
    }
    if balances_after.iter().any(|a| a.0.bits() > 112) {
        return Err("V2_SWAP_RESERVE_OVERFLOW".into());
    }
    let mut state = source.clone();
    state.raw_balance0 = balances_after[0].clone();
    state.raw_balance1 = balances_after[1].clone();
    let elapsed = (timestamp as u32).wrapping_sub(source.block_timestamp_last);
    if elapsed != 0 && !reserves[0].0.is_zero() && !reserves[1].0.is_zero() {
        let modulus = N::one() << 256usize;
        state.price0_cumulative_last = amount(
            (&source.price0_cumulative_last.0
                + ((&reserves[1].0 << 112usize) / &reserves[0].0) * elapsed)
                % &modulus,
        );
        state.price1_cumulative_last = amount(
            (&source.price1_cumulative_last.0
                + ((&reserves[0].0 << 112usize) / &reserves[1].0) * elapsed)
                % &modulus,
        );
    }
    state.block_timestamp_last = timestamp as u32;
    Ok(SettleExpected {
        reserve0: balances_after[0].0.clone(),
        reserve1: balances_after[1].0.clone(),
        state,
        amount0_in: in0,
        amount1_in: in1,
    })
}

fn aero_f(x: &N, y: &N) -> N {
    ((x * y) / WAD) * ((x * x) / WAD + (y * y) / WAD) / WAD
}
fn aero_d(x: &N, y: &N) -> N {
    (N::from(3u8) * x * ((y * y) / WAD) / WAD) + (((x * x) / WAD) * x / WAD)
}
fn aero_k(x: &N, y: &N, d: [&N; 2]) -> N {
    aero_f(&((x * WAD) / d[0]), &((y * WAD) / d[1]))
}
fn aero_y(x: &N, target: &N, mut y: N, d: [&N; 2], velo: bool) -> Result<N, String> {
    for _ in 0..255 {
        let k = aero_f(x, &y);
        if k < *target {
            let mut dy = ((target - &k) * WAD) / aero_d(x, &y);
            if dy.is_zero() {
                let yp = &y + 1u8;
                if if velo {
                    aero_f(x, &yp)
                } else {
                    aero_k(x, &yp, d)
                } > *target
                {
                    return Ok(yp);
                }
                dy = N::one();
            }
            y += dy;
        } else {
            let mut dy = ((&k - target) * WAD) / aero_d(x, &y);
            if dy.is_zero() {
                if k == *target || aero_f(x, &(&y - 1u8)) < *target {
                    return Ok(y);
                }
                dy = N::one();
            }
            y -= dy;
        }
    }
    Err("AERO_STABLE_DID_NOT_CONVERGE".into())
}

fn aero_reference(pool: &Pool, input: &N, zero: bool, velo: bool) -> Result<(N, Pool), String> {
    let stable = pool.protocol.ends_with("stable");
    let s = pool.stable.as_ref().ok_or("STABLE_STATE_REQUIRED")?;
    if input.is_zero() || pool.fee_numerator > 300 {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    let fee = input * pool.fee_numerator / 10000u64;
    let effective = input - fee;
    let i = if zero { 0 } else { 1 };
    let j = 1 - i;
    let out = if !stable {
        (&effective * [&pool.reserve0.0, &pool.reserve1.0][j])
            / ([&pool.reserve0.0, &pool.reserve1.0][i] + &effective)
    } else {
        let d = [&s.rate0.0, &s.rate1.0];
        let x = ([&pool.reserve0.0, &pool.reserve1.0][i] * WAD) / d[i];
        let y = ([&pool.reserve0.0, &pool.reserve1.0][j] * WAD) / d[j];
        let dx = (&effective * WAD) / d[i];
        let target = aero_k(&pool.reserve0.0, &pool.reserve1.0, d);
        let next_y = aero_y(&(x + dx), &target, y.clone(), d, velo)?;
        ((y - next_y) * d[j]) / WAD
    };
    if out.is_zero() || out >= *[&pool.reserve0.0, &pool.reserve1.0][j] {
        return Err("INSUFFICIENT_OUTPUT".into());
    }
    let mut next = pool.clone();
    let (b0, b1) = if let Some(raw) = s.raw_balances() {
        let mut after0 = raw[0].0.clone();
        let mut after1 = raw[1].0.clone();
        if zero {
            after0 += input;
            after1 -= &out;
        } else {
            after1 += input;
            after0 -= &out;
        }
        let reserve_after0 = &pool.reserve0.0 - if zero { N::zero() } else { out.clone() };
        let reserve_after1 = &pool.reserve1.0 - if zero { out.clone() } else { N::zero() };
        let inferred0 = if after0 > reserve_after0 {
            &after0 - reserve_after0
        } else {
            N::zero()
        };
        let inferred1 = if after1 > reserve_after1 {
            &after1 - reserve_after1
        } else {
            N::zero()
        };
        if inferred0.is_zero() && inferred1.is_zero() {
            return Err("AERO_INSUFFICIENT_INPUT".into());
        }
        (
            after0 - &inferred0 * pool.fee_numerator / 10000u64,
            after1 - &inferred1 * pool.fee_numerator / 10000u64,
        )
    } else {
        let mut after0 = pool.reserve0.0.clone();
        let mut after1 = pool.reserve1.0.clone();
        if zero {
            after0 += &effective;
            after1 -= &out;
        } else {
            after1 += &effective;
            after0 -= &out;
        }
        (after0, after1)
    };
    let before_k = if stable {
        aero_k(&pool.reserve0.0, &pool.reserve1.0, [&s.rate0.0, &s.rate1.0])
    } else {
        &pool.reserve0.0 * &pool.reserve1.0
    };
    let after_k = if stable {
        aero_k(&b0, &b1, [&s.rate0.0, &s.rate1.0])
    } else {
        &b0 * &b1
    };
    if after_k < before_k {
        return Err("AERO_POST_SWAP_INVARIANT".into());
    }
    next.reserve0 = amount(b0);
    next.reserve1 = amount(b1);
    let nr0 = next.reserve0.clone();
    let nr1 = next.reserve1.clone();
    if let Some(st) = next.stable.as_mut() {
        if st.raw_balance0.is_some() {
            st.raw_balance0 = Some(nr0);
            st.raw_balance1 = Some(nr1);
        }
    }
    Ok((out, next))
}

fn aero_out_reference(
    pool: &Pool,
    target: &N,
    zero: bool,
    velo: bool,
) -> Result<(N, Pool), String> {
    if target.is_zero() {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    let mut low = N::zero();
    let mut high = N::one();
    while high.bits() <= U256 {
        match aero_reference(pool, &high, zero, velo) {
            Ok((out, _)) if out >= *target => break,
            Ok(_) => {
                low = high.clone();
                high <<= 1usize;
            }
            Err(error) => {
                assert!(
                    matches!(
                        error.as_str(),
                        "INSUFFICIENT_OUTPUT" | "AERO_POST_SWAP_INVARIANT"
                    ),
                    "unexpected reference search error {error}"
                );
                low = high.clone();
                high <<= 1usize;
            }
        }
    }
    if high.bits() > U256 {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    while &high - &low > N::one() {
        let mid = (&low + &high) >> 1usize;
        if aero_reference(pool, &mid, zero, velo)
            .map(|(out, _)| out >= *target)
            .unwrap_or(false)
        {
            high = mid;
        } else {
            low = mid;
        }
    }
    let (out, next) = aero_reference(pool, &high, zero, velo)?;
    if out < *target {
        return Err("AERO_POST_SWAP_INVARIANT".into());
    }
    Ok((high, next))
}

/// Fixed-output reference follows the Pair's output-side settlement.  It is
/// intentionally separate from `aero_reference`, since reusing an exact-input
/// result would silently turn an arbitrary target into a reachable output.
fn aero_fixed_out_reference(pool: &Pool, target: &N, zero: bool) -> Result<(N, Pool), String> {
    let s = pool.stable.as_ref().ok_or("STABLE_STATE_REQUIRED")?;
    if pool.fee_numerator > 300 || target.is_zero() {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let reserves = [&pool.reserve0.0, &pool.reserve1.0];
    if target >= reserves[j] || reserves[i].is_zero() {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    let next_out = reserves[j] - target;
    let fee = N::from(pool.fee_numerator);
    let before = if pool.protocol.ends_with("stable") {
        aero_k(reserves[0], reserves[1], [&s.rate0.0, &s.rate1.0])
    } else {
        reserves[0] * reserves[1]
    };
    let reaches = |gross: &N| {
        let next_in = reserves[i] + gross - gross * &fee / 10_000u64;
        let after = if pool.protocol.ends_with("stable") {
            let mut n = [reserves[0].clone(), reserves[1].clone()];
            n[i] = next_in;
            n[j] = next_out.clone();
            aero_k(&n[0], &n[1], [&s.rate0.0, &s.rate1.0])
        } else {
            let mut n = [reserves[0].clone(), reserves[1].clone()];
            n[i] = next_in;
            n[j] = next_out.clone();
            &n[0] * &n[1]
        };
        after >= before
    };
    let mut low = N::zero();
    let mut high = N::one();
    while !reaches(&high) {
        low = high.clone();
        high <<= 1usize;
        if high.bits() > 256 {
            return Err("INSUFFICIENT_OUTPUT".into());
        }
    }
    while &high - &low > N::one() {
        let mid = (&low + &high) >> 1usize;
        if reaches(&mid) {
            high = mid;
        } else {
            low = mid;
        }
    }
    let next_in = reserves[i] + &high - &high * &fee / 10_000u64;
    let mut next = pool.clone();
    if zero {
        next.reserve0 = amount(next_in);
        next.reserve1 = amount(next_out);
    } else {
        next.reserve1 = amount(next_in);
        next.reserve0 = amount(next_out);
    }
    Ok((high, next))
}

fn raw_settle_side_reference(
    balance: &N,
    reserve_after_output: &N,
    fee: &N,
) -> Result<(N, bool), String> {
    if balance <= reserve_after_output {
        return Ok((balance.clone(), false));
    }
    let inferred = balance - reserve_after_output;
    let fee_amount = &inferred * fee / 10_000u64;
    Ok((balance - fee_amount, true))
}

/// Pair.swap exact-output reference with independently supplied raw balances.
/// Both legs infer transfers from observed balances, charge each inferred leg
/// with floor division, and then check the post-transfer invariant.
fn aero_raw_fixed_out_reference(pool: &Pool, target: &N, zero: bool) -> Result<(N, Pool), String> {
    let state = pool.stable.as_ref().ok_or("STABLE_STATE_REQUIRED")?;
    let raw = state.raw_balances().ok_or("AERO_RAW_BALANCE_REQUIRED")?;
    if pool.fee_numerator > 300 || target.is_zero() {
        return Err("AERO_INPUT_PARAMETERS".into());
    }
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let reserves = [&pool.reserve0.0, &pool.reserve1.0];
    let raws = [&raw[0].0, &raw[1].0];
    if target >= reserves[j] || target >= raws[j] {
        return Err("AERO_ACTUAL_OUTPUT_CAPACITY_LIMIT".into());
    }
    let fee = N::from(pool.fee_numerator);
    let next_out_balance = raws[j] - target;
    let reserve_out_after = reserves[j] - target;
    let (next_out, output_inferred) =
        raw_settle_side_reference(&next_out_balance, &reserve_out_after, &fee)?;
    let invariant_before = if pool.protocol.ends_with("stable") {
        aero_k(reserves[0], reserves[1], [&state.rate0.0, &state.rate1.0])
    } else {
        reserves[0] * reserves[1]
    };
    let invariant = |next_in: &N| {
        if pool.protocol.ends_with("stable") {
            let mut b = [reserves[0].clone(), reserves[1].clone()];
            b[i] = next_in.clone();
            b[j] = next_out.clone();
            aero_k(&b[0], &b[1], [&state.rate0.0, &state.rate1.0])
        } else {
            let mut b = [reserves[0].clone(), reserves[1].clone()];
            b[i] = next_in.clone();
            b[j] = next_out.clone();
            &b[0] * &b[1]
        }
    };
    let reaches = |gross: &N| -> Result<bool, String> {
        let observed_input = raws[i] + gross;
        let (next_in, input_inferred) =
            raw_settle_side_reference(&observed_input, reserves[i], &fee)?;
        if !input_inferred && !output_inferred {
            return Ok(false);
        }
        Ok(invariant(&next_in) >= invariant_before)
    };
    let mut low = N::zero();
    let mut high = N::one();
    while !reaches(&high)? {
        low = high.clone();
        high <<= 1usize;
        if high.bits() > 256 {
            return Err("AERO_ACTUAL_OUTPUT_CAPACITY_LIMIT".into());
        }
    }
    while &high - &low > N::one() {
        let mid = (&low + &high) >> 1usize;
        if reaches(&mid)? {
            high = mid;
        } else {
            low = mid;
        }
    }
    let (next_in, input_inferred) =
        raw_settle_side_reference(&(raws[i] + &high), reserves[i], &fee)?;
    if !input_inferred && !output_inferred {
        return Err("AERO_POST_SWAP_INVARIANT".into());
    }
    if invariant(&next_in) < invariant_before {
        return Err("AERO_POST_SWAP_INVARIANT".into());
    }
    let mut next = pool.clone();
    if zero {
        next.reserve0 = amount(next_in);
        next.reserve1 = amount(next_out);
    } else {
        next.reserve1 = amount(next_in);
        next.reserve0 = amount(next_out);
    }
    let next0 = next.reserve0.clone();
    let next1 = next.reserve1.clone();
    if let Some(s) = next.stable.as_mut() {
        s.raw_balance0 = Some(next0);
        s.raw_balance1 = Some(next1);
    }
    Ok((high, next))
}

fn aero_raw_gross_reaches(pool: &Pool, target: &N, zero: bool, gross: &N) -> Result<bool, String> {
    let state = pool.stable.as_ref().ok_or("STABLE_STATE_REQUIRED")?;
    let raw = state.raw_balances().ok_or("AERO_RAW_BALANCE_REQUIRED")?;
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let reserves = [&pool.reserve0.0, &pool.reserve1.0];
    let raws = [&raw[0].0, &raw[1].0];
    if target >= reserves[j] || target >= raws[j] {
        return Ok(false);
    }
    let fee = N::from(pool.fee_numerator);
    let (next_out, output_inferred) =
        raw_settle_side_reference(&(raws[j] - target), &(reserves[j] - target), &fee)?;
    let (next_in, input_inferred) =
        raw_settle_side_reference(&(raws[i] + gross), reserves[i], &fee)?;
    if !input_inferred && !output_inferred {
        return Ok(false);
    }
    let before = if pool.protocol.ends_with("stable") {
        aero_k(reserves[0], reserves[1], [&state.rate0.0, &state.rate1.0])
    } else {
        reserves[0] * reserves[1]
    };
    let after = if pool.protocol.ends_with("stable") {
        let mut b = [reserves[0].clone(), reserves[1].clone()];
        b[i] = next_in;
        b[j] = next_out;
        aero_k(&b[0], &b[1], [&state.rate0.0, &state.rate1.0])
    } else {
        let mut b = [reserves[0].clone(), reserves[1].clone()];
        b[i] = next_in;
        b[j] = next_out;
        &b[0] * &b[1]
    };
    Ok(after >= before)
}

fn compare_in(pool: &Pool, input: N, zero: bool, expected: Result<(N, Pool), String>) {
    let actual = quote_exact_in(pool, &amount(input.clone()), zero);
    match (expected, actual) {
        (Ok((out, next)), Ok(got)) => {
            assert_eq!(got.amount_out.0, out);
            assert_eq!(got.consumed_in.0, input);
            assert_eq!(got.remaining_in, Amount::zero());
            assert_eq!(got.next_pool, next);
        }
        (Err(code), Err(got)) => assert_eq!(got.0, code, "error code"),
        (a, b) => panic!("single-sided result mismatch expected={a:?} actual={b:?}"),
    }
}

fn compare_out(pool: &Pool, output: N, zero: bool, expected: Result<(N, Pool), String>) {
    let actual = exact_out::quote_exact_out(pool, &amount(output.clone()), zero);
    match (expected, actual) {
        (Ok((input, next)), Ok(got)) => {
            assert_eq!(got.amount_in.0, input);
            assert_eq!(got.amount_out.0, output);
            assert_eq!(got.next_pool, next);
        }
        (Err(code), Err(got)) => assert_eq!(got.0, code, "error code"),
        (a, b) => panic!("single-sided exact-out mismatch expected={a:?} actual={b:?}"),
    }
}

fn reserve(r: Rng) -> (Rng, N) {
    let (r, e) = r.range(0, 108);
    let (r, m) = r.range(1, 999);
    (r, (N::one() << e) * m / 100u64)
}

#[test]
fn v2_random_differential_fixture_replays_are_independent() {
    let data: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v2-complete.json")).unwrap();
    let cases = data["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 24);
    for c in cases {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let input: N = c["amount_in"].as_str().unwrap().parse().unwrap();
        let zero = c["direction"] == "token0-to-token1";
        let ts = c["execution_timestamp"].as_u64().unwrap();
        let got = xone_protocol_math::v2_complete::quote_exact_in_at(
            &p,
            &amount(input.clone()),
            zero,
            ts,
        );
        if c["expected"]["status"] != "success" {
            match (v2_state_reference(&p, &input, zero, ts), got) {
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => panic!("V2 fixture error mismatch {expected:?} {actual:?}"),
            }
        } else {
            let got = got.unwrap();
            let expected: Pool =
                serde_json::from_value(c["expected"]["pool_after"].clone()).unwrap();
            assert_eq!(got.amount_out.to_string(), c["expected"]["amount_out"]);
            assert_eq!(got.next_pool, expected);
            let (_, model) = v2_state_reference(&p, &input, zero, ts).unwrap();
            assert_eq!(model, expected);
        }
    }
}

#[test]
fn aerodrome_and_velodrome_fixture_replays_bind_outputs_and_post_balances() {
    let stable: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let cases = stable["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 180);
    let mut aero_cases = 0usize;
    for case in cases {
        let p: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        if p.protocol.starts_with("aerodrome-v2-") {
            aero_cases += 1;
            let input: N = case["input"].as_str().unwrap().parse().unwrap();
            let zero = case["zero_for_one"].as_bool().unwrap();
            let expected = &case["expected"];
            let actual = quote_exact_in(&p, &amount(input.clone()), zero);
            let model = aero_reference(&p, &input, zero, false);
            if expected["amount_out"].as_str() == Some("0") {
                match (model, actual) {
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (expected, actual) => {
                        panic!("stable fixture error mismatch {expected:?} {actual:?}")
                    }
                }
            } else {
                let actual = actual.unwrap();
                let (out, next) = model.unwrap();
                assert_eq!(actual.amount_out.to_string(), expected["amount_out"]);
                assert_eq!(actual.amount_out.0, out);
                assert_eq!(actual.next_pool, next);
                assert_eq!(next.reserve0.to_string(), expected["next_balances"][0]);
                assert_eq!(next.reserve1.to_string(), expected["next_balances"][1]);
            }
        }
    }
    assert_eq!(aero_cases, 72);

    let velo: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/velodrome-v2-quotes.json"
    ))
    .unwrap();
    let cases = velo["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 216);
    for case in cases {
        let p: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let input: N = case["input"].as_str().unwrap().parse().unwrap();
        let zero = case["zero_for_one"].as_bool().unwrap();
        let actual = quote_exact_in(&p, &amount(input.clone()), zero);
        let model = aero_reference(&p, &input, zero, true);
        if case["expected"]["reverted"] == true {
            match (model, actual) {
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => {
                    panic!("Velodrome fixture error mismatch {expected:?} {actual:?}")
                }
            }
        } else {
            let actual = actual.unwrap();
            let (out, next) = model.unwrap();
            assert_eq!(actual.amount_out.0, out);
            assert_eq!(actual.next_pool, next);
            assert_eq!(
                next.reserve0.to_string(),
                case["expected"]["next_balances"][0]
            );
            assert_eq!(
                next.reserve1.to_string(),
                case["expected"]["next_balances"][1]
            );
        }
    }
}

#[test]
fn v2_random_differential_exact_in_out_and_complete_state() {
    let profiles = [
        ("uniswap-v2", 3, 1000),
        ("sushiswap-v2", 3, 1000),
        ("pancake-v1", 2, 1000),
        ("pancake-v2", 25, 10000),
    ];
    for (profile, fee, den) in profiles {
        for zero in [true, false] {
            let mut r = Rng(0x76325f0000 ^ profile.as_bytes()[0] as u64 ^ zero as u64);
            let mut in_ok = 0usize;
            let mut out_ok = 0usize;
            while in_ok < 200 || out_ok < 200 {
                let (rr, r0) = reserve(r);
                let (rr, r1) = reserve(rr);
                r = rr;
                let p = generic_pool(
                    profile,
                    fee,
                    den,
                    r0.clone().max(N::from(10_000u64)),
                    r1.clone().max(N::from(10_000u64)),
                );
                let (rr, multiplier) = r.range(1, 10);
                r = rr;
                let base = if zero { &p.reserve0.0 } else { &p.reserve1.0 };
                let input = (base / 1_000u64).max(N::one()) * multiplier;
                if in_ok < 200 {
                    compare_in(&p, input.clone(), zero, cp_reference(&p, &input, zero));
                    in_ok += 1;
                }
                if out_ok < 200 {
                    let q = cp_reference(&p, &input, zero).unwrap();
                    compare_out(&p, q.0.clone(), zero, cp_out_reference(&p, &q.0, zero));
                    out_ok += 1;
                }
            }
            assert_eq!((in_ok, out_ok), (200, 200));
            eprintln!("profile={profile} direction={zero} exact_in_success={in_ok} exact_out_success={out_ok}");
        }
    }
    for pancake in [false, true] {
        for zero in [true, false] {
            let mut r = Rng(0x434f4d504c455445 ^ pancake as u64 ^ zero as u64);
            let mut in_ok = 0usize;
            let mut out_ok = 0usize;
            while in_ok < 200 || out_ok < 200 {
                let (rr, a) = reserve(r);
                let (rr, b) = reserve(rr);
                let (rr, donation) = rr.range(0, 1000);
                r = rr;
                let r0 = a.max(N::from(10_000u64));
                let r1 = b.max(N::from(10_000u64));
                let p = complete_pool(
                    r0.clone(),
                    r1.clone(),
                    &r0 + N::from(donation),
                    r1.clone(),
                    0xfffffff0,
                    (N::one() << 256usize) - N::from(3u8),
                    N::from(5u8),
                    1,
                    pancake,
                );
                let (rr, multiplier) = r.range(1, 10);
                r = rr;
                let base = if zero { &p.reserve0.0 } else { &p.reserve1.0 };
                let input = (base / 1_000u64).max(N::one()) * multiplier;
                if in_ok < 200 {
                    let expected = v2_state_reference(&p, &input, zero, 18).unwrap();
                    let got = xone_protocol_math::v2_complete::quote_exact_in_at(
                        &p,
                        &amount(input.clone()),
                        zero,
                        18,
                    )
                    .unwrap();
                    assert_eq!(got.amount_out.0, expected.0);
                    assert_eq!(got.next_pool, expected.1);
                    let source = p.v2.as_ref().unwrap().swap.as_ref().unwrap();
                    let transition = xone_protocol_math::v2_complete::quote_transition(
                        [&p.reserve0, &p.reserve1],
                        source,
                        &amount(input.clone()),
                        zero,
                        18,
                    )
                    .unwrap();
                    assert_eq!(transition.reserve0, expected.1.reserve0);
                    assert_eq!(transition.reserve1, expected.1.reserve1);
                    assert_eq!(
                        transition.state,
                        expected.1.v2.as_ref().unwrap().swap.clone().unwrap()
                    );
                    assert_eq!(
                        transition.amount0_out,
                        if zero {
                            Amount::zero()
                        } else {
                            amount(expected.0.clone())
                        }
                    );
                    assert_eq!(
                        transition.amount1_out,
                        if zero {
                            amount(expected.0.clone())
                        } else {
                            Amount::zero()
                        }
                    );
                    let zero_amount = Amount::zero();
                    let outputs = if zero {
                        [&zero_amount, &amount(expected.0.clone())]
                    } else {
                        [&amount(expected.0.clone()), &zero_amount]
                    };
                    let settled = xone_protocol_math::v2_complete::settle_swap(
                        [&p.reserve0, &p.reserve1],
                        source,
                        outputs,
                        [&expected.1.reserve0, &expected.1.reserve1],
                        18,
                    )
                    .unwrap();
                    assert_eq!(settled, transition);
                    in_ok += 1;
                }
                if out_ok < 200 {
                    let target = v2_state_reference(&p, &input, zero, 18).unwrap().0;
                    let expected = v2_out_reference(&p, &target, zero, 18);
                    let got = xone_protocol_math::v2_complete::quote_exact_out(
                        &p,
                        &amount(target.clone()),
                        zero,
                        18,
                    );
                    match (expected, got) {
                        (Ok((i, n)), Ok(g)) => {
                            assert_eq!(g.consumed_in.0, i);
                            assert_eq!(g.next_pool, n);
                        }
                        (Err(e), Err(g)) => assert_eq!(e, g.0),
                        (a, b) => panic!("complete exact-out mismatch {a:?} {b:?}"),
                    };
                    out_ok += 1;
                }
            }
            assert_eq!((in_ok, out_ok), (200, 200));
            eprintln!("complete pancake={pancake} direction={zero} exact_in_success={in_ok} exact_out_success={out_ok}");
        }
    }
}

#[test]
fn v2_amounts_cover_micro_normal_large_and_uint256_scale() {
    for (profile, fee, den) in [
        ("uniswap-v2", 3u64, 1000u64),
        ("sushiswap-v2", 3, 1000),
        ("pancake-v1", 2, 1000),
        ("pancake-v2", 25, 10000),
    ] {
        for zero in [true, false] {
            let mut r = Rng(0xa0_0000 ^ profile.as_bytes()[0] as u64 ^ zero as u64);
            let mut category_success = [0usize; 4];
            let mut category_rejected = [0usize; 4];
            for category in 0..4 {
                for _ in 0..40 {
                    let (rr, r0) = reserve(r);
                    let (rr, r1) = reserve(rr);
                    r = rr;
                    let pool = generic_pool(
                        profile,
                        fee,
                        den,
                        r0.max(N::from(1000u64)),
                        r1.max(N::from(1000u64)),
                    );
                    let reserve_in = if zero {
                        &pool.reserve0.0
                    } else {
                        &pool.reserve1.0
                    };
                    let (rr, input) = match category {
                        0 => {
                            let (r, x) = r.range(1, 9);
                            (r, N::from(x))
                        }
                        1 => log_amount(r, reserve_in),
                        2 => {
                            let (r, x) = r.range(2, 10);
                            (r, reserve_in * x)
                        }
                        _ => (r, (N::one() << 255usize) - 1u8),
                    };
                    r = rr;
                    let expected = cp_reference(&pool, &input, zero);
                    let actual = quote_exact_in(&pool, &amount(input.clone()), zero);
                    match (expected, actual) {
                        (Ok((out, next)), Ok(got)) => {
                            assert_eq!(got.amount_out.0, out);
                            assert_eq!(got.next_pool, next);
                            category_success[category] += 1;
                        }
                        (Err(code), Err(got)) => {
                            assert_eq!(got.0, code);
                            category_rejected[category] += 1;
                        }
                        (expected, actual) => {
                            panic!("amount scale mismatch {expected:?} {actual:?}")
                        }
                    }
                }
            }
            assert_eq!(
                category_success
                    .iter()
                    .zip(category_rejected.iter())
                    .map(|(ok, bad)| ok + bad)
                    .collect::<Vec<_>>(),
                vec![40, 40, 40, 40],
                "{profile} zero={zero} success={category_success:?} reject={category_rejected:?}"
            );
        }
    }
}

#[test]
fn v2_complete_random_clock_matrix_and_default_clock() {
    for pancake in [false, true] {
        for zero in [true, false] {
            let mut r = Rng(0xc10c_0000 ^ pancake as u64 ^ zero as u64);
            let mut category_counts = [0usize; 4];
            for category in 0..4 {
                for _ in 0..50 {
                    let (rr, a) = r.range(1_000_000, 10_000_000);
                    let (rr, b) = rr.range(1_000_000, 10_000_000);
                    let (rr, d0) = rr.range(0, 10);
                    let (rr, d1) = rr.range(0, 10);
                    let (rr, last) = rr.range(0, u32::MAX as u64);
                    let (rr, p0lo) = rr.next();
                    let (rr, p1lo) = rr.next();
                    r = rr;
                    let r0 = N::from(a);
                    let r1 = N::from(b);
                    let raw0 = &r0 + (&r0 * d0 / 100u64);
                    let raw1 = &r1 + (&r1 * d1 / 100u64);
                    let p0 = (N::from(p0lo) << 192usize) | N::from(p1lo);
                    let (p1hi, p1lo) = r.next();
                    r = p1hi;
                    let p1 = (N::from(p1lo) << 192usize) | N::from(p0lo);
                    let (bank, execution) = match category {
                        0 => (last, last),
                        1 => (last.saturating_sub(1), last as u64 + 1),
                        2 => (last.saturating_sub(1_000_000), last as u64 + 1_000_000),
                        _ => (0, 5),
                    };
                    let p = complete_pool(
                        r0.clone(),
                        r1.clone(),
                        raw0,
                        raw1,
                        if category == 3 {
                            u32::MAX - 3
                        } else {
                            last as u32
                        },
                        p0,
                        p1,
                        bank,
                        pancake,
                    );
                    let base = if zero { &r0 } else { &r1 };
                    let input = (base / 10_000u64).max(N::one());
                    let expected = v2_state_reference(&p, &input, zero, execution);
                    let actual = xone_protocol_math::v2_complete::quote_exact_in_at(
                        &p,
                        &amount(input.clone()),
                        zero,
                        execution,
                    );
                    match (expected, actual) {
                        (Ok((out, next)), Ok(got)) => {
                            assert_eq!(got.amount_out.0, out);
                            assert_eq!(got.next_pool, next);
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => panic!(
                            "clock category {category} mismatch expected={expected:?} actual={actual:?}"
                        ),
                    }
                    let expected_default = v2_state_reference(&p, &input, zero, bank);
                    let actual_default =
                        xone_protocol_math::v2_complete::quote_exact_in(&p, &amount(input), zero);
                    match (expected_default, actual_default) {
                        (Ok((out, next)), Ok(got)) => {
                            assert_eq!(got.amount_out.0, out);
                            assert_eq!(got.next_pool, next);
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("default clock mismatch expected={expected:?} actual={actual:?}")
                        }
                    }
                    category_counts[category] += 1;
                }
            }
            assert_eq!(category_counts, [50, 50, 50, 50]);
        }
    }
}

#[test]
fn v2_complete_settle_random_balances_and_underpayment_codes() {
    let mut r = Rng(0x5e771e_0001);
    for pancake in [false, true] {
        for _ in 0..100 {
            let (rr, a) = r.range(2_000_000, 20_000_000);
            let (rr, b) = rr.range(2_000_000, 20_000_000);
            let (rr, direction) = rr.pick(2);
            let (rr, extra0) = rr.range(0, 10_000);
            let (rr, extra1) = rr.range(0, 10_000);
            r = rr;
            let p = complete_pool(
                N::from(a),
                N::from(b),
                N::from(a),
                N::from(b),
                100,
                N::from(7u64) << 240usize,
                N::from(11u64) << 240usize,
                100,
                pancake,
            );
            let rin = if direction == 0 {
                &p.reserve0.0
            } else {
                &p.reserve1.0
            };
            let rout = if direction == 0 {
                &p.reserve1.0
            } else {
                &p.reserve0.0
            };
            let input = (rin / 1000u64).max(N::one());
            let out = cp_in(
                rin,
                rout,
                &input,
                if pancake { 25 } else { 3 },
                if pancake { 10_000 } else { 1000 },
            )
            .unwrap()
            .0;
            let b0 = if direction == 0 {
                &p.reserve0.0 + &input + extra0
            } else {
                &p.reserve0.0 - &out + extra0
            };
            let b1 = if direction == 0 {
                &p.reserve1.0 - &out + extra1
            } else {
                &p.reserve1.0 + &input + extra1
            };
            let output0 = if direction == 0 {
                N::zero()
            } else {
                out.clone()
            };
            let output1 = if direction == 0 {
                out.clone()
            } else {
                N::zero()
            };
            let ts = 200u64;
            let source = p.v2.as_ref().unwrap().swap.as_ref().unwrap();
            let expected = settle_reference(
                [&p.reserve0, &p.reserve1],
                source,
                [&amount(output0.clone()), &amount(output1.clone())],
                [&amount(b0.clone()), &amount(b1.clone())],
                ts,
            )
            .unwrap();
            let got = xone_protocol_math::v2_complete::settle_swap(
                [&p.reserve0, &p.reserve1],
                source,
                [&amount(output0), &amount(output1)],
                [&amount(b0.clone()), &amount(b1.clone())],
                ts,
            )
            .unwrap();
            assert_eq!(got.reserve0.0, expected.reserve0);
            assert_eq!(got.reserve1.0, expected.reserve1);
            assert_eq!(got.state, expected.state);
            assert_eq!(got.amount0_in.0, expected.amount0_in);
            assert_eq!(got.amount1_in.0, expected.amount1_in);

            // Fund one side just below the independently computed requirement.
            // This is a genuine K failure, rather than a duplicated success
            // balance copied from the preceding call.
            let bad_b0 = if direction == 0 {
                &p.reserve0.0 + 1u8
            } else {
                &p.reserve0.0 - &out
            };
            let bad_b1 = if direction == 0 {
                &p.reserve1.0 - &out
            } else {
                &p.reserve1.0 + 1u8
            };
            let expected_bad = settle_reference(
                [&p.reserve0, &p.reserve1],
                source,
                [
                    &amount(if direction == 0 {
                        N::zero()
                    } else {
                        out.clone()
                    }),
                    &amount(if direction == 0 {
                        out.clone()
                    } else {
                        N::zero()
                    }),
                ],
                [&amount(bad_b0.clone()), &amount(bad_b1.clone())],
                ts,
            );
            let bad_out0 = if direction == 0 {
                N::zero()
            } else {
                out.clone()
            };
            let bad_out1 = if direction == 0 {
                out.clone()
            } else {
                N::zero()
            };
            let actual_bad = xone_protocol_math::v2_complete::settle_swap(
                [&p.reserve0, &p.reserve1],
                source,
                [&amount(bad_out0), &amount(bad_out1)],
                [&amount(bad_b0), &amount(bad_b1)],
                ts,
            );
            match (expected_bad, actual_bad) {
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => panic!("underpayment mismatch {expected:?} {actual:?}"),
            }
        }
    }
}

#[test]
fn v2_complete_settle_exact_k_equality_and_minus_one_invariant() {
    let mut r = Rng(0x4be0_0001);
    for pancake in [false, true] {
        let (fee, scale) = if pancake {
            (25u64, 10_000u64)
        } else {
            (3, 1000)
        };
        for zero in [true, false] {
            for _ in 0..30 {
                let (rr, q) = r.range(10_000, 100_000);
                let (rr, t) = rr.range(1, 100);
                r = rr;
                let reserve_small = N::from(q);
                let output = N::from(scale - fee) * t;
                let input = N::from(scale) * t;
                let reserve_large = &reserve_small + &output;
                let (r0, r1, b0, b1, o0, o1) = if zero {
                    (
                        reserve_small.clone(),
                        reserve_large.clone(),
                        &reserve_small + &input,
                        reserve_small.clone(),
                        N::zero(),
                        output.clone(),
                    )
                } else {
                    (
                        reserve_large.clone(),
                        reserve_small.clone(),
                        reserve_small.clone(),
                        &reserve_small + &input,
                        output.clone(),
                        N::zero(),
                    )
                };
                let p = complete_pool(
                    r0.clone(),
                    r1.clone(),
                    r0.clone(),
                    r1.clone(),
                    500,
                    N::from(7u8),
                    N::from(11u8),
                    500,
                    pancake,
                );
                let source = p.v2.as_ref().unwrap().swap.as_ref().unwrap();
                let actual = xone_protocol_math::v2_complete::settle_swap(
                    [&p.reserve0, &p.reserve1],
                    source,
                    [&amount(o0.clone()), &amount(o1.clone())],
                    [&amount(b0.clone()), &amount(b1.clone())],
                    500,
                )
                .unwrap();
                assert_eq!(
                    actual.amount0_in.0,
                    if zero { input.clone() } else { N::zero() }
                );
                assert_eq!(
                    actual.amount1_in.0,
                    if zero { N::zero() } else { input.clone() }
                );
                assert_eq!(actual.reserve0.0, b0);
                assert_eq!(actual.reserve1.0, b1);
                let bad_b0 = if zero { b0 - 1u8 } else { b0.clone() };
                let bad_b1 = if zero { b1.clone() } else { b1 - 1u8 };
                let bad = xone_protocol_math::v2_complete::settle_swap(
                    [&p.reserve0, &p.reserve1],
                    source,
                    [&amount(o0), &amount(o1)],
                    [&amount(bad_b0), &amount(bad_b1)],
                    500,
                );
                assert_eq!(bad.unwrap_err().0, "V2_SWAP_INVARIANT");
            }
        }
    }
}

#[test]
fn v2_complete_post_swap_uint112_edges_both_sides() {
    let max = (N::one() << 112usize) - 1u8;
    let mut r = Rng(0x112e_0001);
    for pancake in [false, true] {
        let (fee, scale) = if pancake {
            (25u64, 10_000u64)
        } else {
            (3, 1000)
        };
        for zero in [true, false] {
            for _ in 0..20 {
                let (rr, random_opposite) = r.next();
                r = rr;
                let opposite = (N::one() << 108usize) + N::from(random_opposite);
                let input = &max / 1000u64;
                let reserve_in = &max - &input;
                let reserve_out = opposite;
                let output = cp_in(&reserve_in, &reserve_out, &input, fee, scale)
                    .unwrap()
                    .0;
                let (r0, r1, o0, o1, good0, good1) = if zero {
                    (
                        reserve_in.clone(),
                        reserve_out.clone(),
                        N::zero(),
                        output.clone(),
                        max.clone(),
                        &reserve_out - &output,
                    )
                } else {
                    (
                        reserve_out.clone(),
                        reserve_in.clone(),
                        output.clone(),
                        N::zero(),
                        &reserve_out - &output,
                        max.clone(),
                    )
                };
                let p = complete_pool(
                    r0.clone(),
                    r1.clone(),
                    r0.clone(),
                    r1.clone(),
                    900,
                    N::from(13u8),
                    N::from(17u8),
                    900,
                    pancake,
                );
                let source = p.v2.as_ref().unwrap().swap.as_ref().unwrap();
                let good = xone_protocol_math::v2_complete::settle_swap(
                    [&p.reserve0, &p.reserve1],
                    source,
                    [&amount(o0.clone()), &amount(o1.clone())],
                    [&amount(good0.clone()), &amount(good1.clone())],
                    900,
                )
                .unwrap();
                if zero {
                    assert_eq!(good.reserve0.0, max);
                } else {
                    assert_eq!(good.reserve1.0, max);
                }
                let overflow0 = if zero { &max + 1u8 } else { good0.clone() };
                let overflow1 = if zero { good1 } else { &max + 1u8 };
                let bad = xone_protocol_math::v2_complete::settle_swap(
                    [&p.reserve0, &p.reserve1],
                    source,
                    [&amount(o0), &amount(o1)],
                    [&amount(overflow0), &amount(overflow1)],
                    900,
                );
                assert_eq!(bad.unwrap_err().0, "V2_SWAP_RESERVE_OVERFLOW");
            }
        }
    }
}

#[test]
fn v2_complete_exact_out_accepts_independent_targets() {
    for pancake in [false, true] {
        for zero in [true, false] {
            let mut r = Rng(0xe0c0_0000 ^ pancake as u64 ^ zero as u64);
            let mut successes = 0usize;
            while successes < 200 {
                let (rr, a) = r.range(2_000_000, 9_000_000);
                let (rr, b) = rr.range(2_000_001, 9_000_001);
                let (rr, last) = rr.range(1, 100_000);
                r = rr;
                let p = complete_pool(
                    N::from(a),
                    N::from(b),
                    N::from(a),
                    N::from(b),
                    last as u32,
                    N::from(13u64) << 240usize,
                    N::from(17u64) << 240usize,
                    last,
                    pancake,
                );
                let reserve_out = if zero { &p.reserve1.0 } else { &p.reserve0.0 };
                let (rr, target) = log_target(r, reserve_out);
                r = rr;
                let expected = v2_out_reference(&p, &target, zero, last);
                let actual = xone_protocol_math::v2_complete::quote_exact_out(
                    &p,
                    &amount(target.clone()),
                    zero,
                    last,
                );
                match (expected, actual) {
                    (Ok((input, next)), Ok(got)) => {
                        assert_eq!(got.consumed_in.0, input);
                        assert_eq!(got.amount_out.0, target);
                        assert_eq!(got.next_pool, next);
                        successes += 1;
                    }
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (expected, actual) => {
                        panic!("complete exact-out target mismatch {expected:?} {actual:?}")
                    }
                }
            }
            assert_eq!(successes, 200);
        }
    }
}

#[test]
fn v2_uint112_edges_match_overflow_codes() {
    let max = (N::one() << 112usize) - 1u8;
    for profile in ["uniswap-v2", "sushiswap-v2", "pancake-v1", "pancake-v2"] {
        let p = generic_pool(
            profile,
            if profile == "pancake-v2" {
                25
            } else if profile == "pancake-v1" {
                2
            } else {
                3
            },
            if profile == "pancake-v2" { 10000 } else { 1000 },
            max.clone(),
            max.clone(),
        );
        for zero in [true, false] {
            let got = quote_exact_in(&p, &amount(N::one()), zero).unwrap_err();
            assert_eq!(got.0, "V2_RESERVE_OVERFLOW");
        }
        let p = generic_pool(
            profile,
            if profile == "pancake-v2" {
                25
            } else if profile == "pancake-v1" {
                2
            } else {
                3
            },
            if profile == "pancake-v2" { 10000 } else { 1000 },
            &max - 1u8,
            &max - 1u8,
        );
        for zero in [true, false] {
            compare_in(&p, N::one(), zero, cp_reference(&p, &N::one(), zero));
        }
    }
}

#[test]
fn v2_exact_out_uses_independent_targets_and_checks_minimality() {
    for (profile, fee, den) in [
        ("uniswap-v2", 3u64, 1000u64),
        ("sushiswap-v2", 3, 1000),
        ("pancake-v1", 2, 1000),
        ("pancake-v2", 25, 10000),
    ] {
        for zero in [true, false] {
            let mut r = Rng(0x0u64 ^ profile.as_bytes()[0] as u64 ^ zero as u64);
            let mut successes = 0usize;
            while successes < 200 {
                let (rr, a) = r.range(1_000_000_000, 9_000_000_000);
                let (rr, b) = rr.range(1_000_000_001, 9_000_000_001);
                let (rr, target_seed) = rr.next();
                r = rr;
                let p = generic_pool(profile, fee, den, N::from(a), N::from(b));
                let reserve_out = if zero { &p.reserve1.0 } else { &p.reserve0.0 };
                let (_, target) = log_target(Rng(target_seed), reserve_out);
                let expected = cp_out_reference(&p, &target, zero);
                let actual = exact_out::quote_exact_out(&p, &amount(target.clone()), zero);
                match (expected, actual) {
                    (Ok((input, next)), Ok(got)) => {
                        assert_eq!(got.amount_in.0, input);
                        assert_eq!(got.amount_out.0, target);
                        assert_eq!(got.next_pool, next);
                        let previous = if input > N::one() {
                            quote_exact_in(&p, &amount(&input - 1u8), zero)
                                .map(|q| q.amount_out.0)
                                .unwrap_or_else(|_| N::zero())
                        } else {
                            N::zero()
                        };
                        // Router02 mandates the integer `+1` after division.
                        // Flooring a nonzero fee can make x-1 produce the
                        // same integer output, so the contract formula is
                        // the binding rule in that case.
                        assert!(
                            previous <= target,
                            "profile={profile} zero={zero} input={input} target={target} previous={previous}"
                        );
                        successes += 1;
                    }
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (expected, actual) => {
                        panic!("V2 independent target mismatch {expected:?} {actual:?}")
                    }
                }
            }
            assert_eq!(successes, 200);
            let p = generic_pool(
                profile,
                fee,
                den,
                N::from(2_000_000_000u64),
                N::from(3_000_000_000u64),
            );
            let reserve_out = if zero { &p.reserve1.0 } else { &p.reserve0.0 };
            for target in [
                N::one(),
                reserve_out - 1u8,
                reserve_out.clone(),
                reserve_out + 1u8,
            ] {
                compare_out(
                    &p,
                    target.clone(),
                    zero,
                    cp_out_reference(&p, &target, zero),
                );
            }
        }
    }
}

#[test]
fn v2_reserves_cover_full_uint112_log_range() {
    let max = (N::one() << 112usize) - 1u8;
    for (profile, fee, den) in [
        ("uniswap-v2", 3u64, 1000u64),
        ("sushiswap-v2", 3, 1000),
        ("pancake-v1", 2, 1000),
        ("pancake-v2", 25, 10000),
    ] {
        for zero in [true, false] {
            let mut r = Rng(0x1120_0000 ^ profile.as_bytes()[0] as u64 ^ zero as u64);
            for _ in 0..200 {
                let (rr, e0) = r.range(0, 112);
                let (rr, e1) = rr.range(0, 112);
                let (rr, m0) = rr.range(1, 999);
                let (rr, m1) = rr.range(1, 999);
                r = rr;
                let r0 = ((N::one() << e0) * m0 / 100u64)
                    .max(N::one())
                    .min(max.clone());
                let r1 = ((N::one() << e1) * m1 / 100u64)
                    .max(N::one())
                    .min(max.clone());
                let p = generic_pool(profile, fee, den, r0, r1);
                let reserve_in = if zero { &p.reserve0.0 } else { &p.reserve1.0 };
                let input = (reserve_in / 10_000u64).max(N::one());
                compare_in(&p, input.clone(), zero, cp_reference(&p, &input, zero));
                let (rr, multiplier) = r.range(1, 10);
                let (rr, target_seed) = rr.next();
                r = rr;
                let large_input = reserve_in * multiplier;
                compare_in(
                    &p,
                    large_input.clone(),
                    zero,
                    cp_reference(&p, &large_input, zero),
                );
                let reserve_out = if zero { &p.reserve1.0 } else { &p.reserve0.0 };
                let (_, target) = log_target(Rng(target_seed), reserve_out);
                compare_out(
                    &p,
                    target.clone(),
                    zero,
                    cp_out_reference(&p, &target, zero),
                );
            }
        }
    }
}

#[test]
fn exact_out_divisible_floor_plus_one_is_preserved() {
    for (profile, fee, scale) in [
        ("uniswap-v2", 3u64, 1000u64),
        ("sushiswap-v2", 3, 1000),
        ("pancake-v1", 2, 1000),
        ("pancake-v2", 25, 10000),
    ] {
        let mut r = Rng(0xf100_0000 ^ profile.as_bytes()[0] as u64);
        for zero in [true, false] {
            for _ in 0..30 {
                let (rr, output) = r.range(100, 10_000_000);
                r = rr;
                let rin = N::from(scale - fee);
                let rout = N::from(output + scale);
                let p = generic_pool(
                    profile,
                    fee,
                    scale,
                    if zero { rin.clone() } else { rout.clone() },
                    if zero { rout.clone() } else { rin.clone() },
                );
                let target = N::from(output);
                let expected = cp_out_reference(&p, &target, zero).unwrap();
                let required = if matches!(profile, "pancake-v1" | "pancake-v2") {
                    &target + 1u8
                } else {
                    target.clone()
                };
                assert_eq!(expected.0, required);
                let actual = exact_out::quote_exact_out(&p, &amount(target.clone()), zero).unwrap();
                assert_eq!(actual.amount_in.0, expected.0);
                assert_eq!(actual.next_pool, expected.1);
            }
        }
    }
    for pancake in [false, true] {
        let (fee, scale) = if pancake {
            (25u64, 10_000u64)
        } else {
            (3, 1000)
        };
        let mut r = Rng(0xf200_0000 ^ pancake as u64);
        for zero in [true, false] {
            for _ in 0..30 {
                let (rr, output) = r.range(100, 10_000_000);
                r = rr;
                let rin = N::from(scale - fee);
                let rout = N::from(output + scale);
                let p = complete_pool(
                    if zero { rin.clone() } else { rout.clone() },
                    if zero { rout.clone() } else { rin.clone() },
                    if zero { rin.clone() } else { rout.clone() },
                    if zero { rout.clone() } else { rin.clone() },
                    77,
                    N::from(3u8),
                    N::from(5u8),
                    77,
                    pancake,
                );
                let target = N::from(output);
                let expected = v2_out_reference(&p, &target, zero, 77).unwrap();
                assert_eq!(expected.0, &target + 1u8);
                let actual = xone_protocol_math::v2_complete::quote_exact_out(
                    &p,
                    &amount(target.clone()),
                    zero,
                    77,
                )
                .unwrap();
                assert_eq!(actual.consumed_in.0, expected.0);
                assert_eq!(actual.next_pool, expected.1);
            }
        }
    }
}

#[test]
fn aerodrome_velodrome_random_differential_exact_in_out() {
    for protocol in [
        "aerodrome-v2-volatile",
        "aerodrome-v2-stable",
        "velodrome-v2-volatile",
        "velodrome-v2-stable",
    ] {
        for zero in [true, false] {
            let stable = protocol.ends_with("stable");
            let velo = protocol.starts_with("velo");
            let mut r = Rng(0xa3e0_0000 ^ protocol.as_bytes()[0] as u64 ^ zero as u64);
            let mut in_ok = 0usize;
            let mut out_ok = 0usize;
            while in_ok < 200 || out_ok < 200 {
                let (rr, a) = r.range(10_000, 2_000_000);
                let (rr, b) = rr.range(10_000, 2_000_000);
                let (rr, d0) = rr.range(0, 18);
                let (rr, d1) = rr.range(0, 18);
                let (rr, fee) = rr.pick(4);
                r = rr;
                let fee = [0, 4, 30, 300][fee as usize];
                let r0 = N::from(a) * N::from(10u8).pow(d0 as u32);
                let r1 = N::from(b) * N::from(10u8).pow(d1 as u32);
                let p = aero_pool(
                    protocol,
                    r0.clone(),
                    r1.clone(),
                    d0 as u32,
                    d1 as u32,
                    fee,
                    None,
                );
                let (rr, multiplier) = r.range(1, 10);
                r = rr;
                let base = if zero { &p.reserve0.0 } else { &p.reserve1.0 };
                let input = (base / 1_000u64).max(N::one()) * multiplier;
                let expected = aero_reference(&p, &input, zero, velo);
                match expected {
                    Ok(expected_quote) => {
                        if in_ok < 200 {
                            let got = if velo {
                                xone_protocol_math::aerodrome::quote_exact_in_velodrome(
                                    [&p.reserve0.0, &p.reserve1.0],
                                    [
                                        &p.stable.as_ref().unwrap().rate0.0,
                                        &p.stable.as_ref().unwrap().rate1.0,
                                    ],
                                    fee,
                                    &input,
                                    zero,
                                    stable,
                                )
                                .unwrap()
                            } else {
                                xone_protocol_math::aerodrome::quote_exact_in(
                                    [&p.reserve0.0, &p.reserve1.0],
                                    [
                                        &p.stable.as_ref().unwrap().rate0.0,
                                        &p.stable.as_ref().unwrap().rate1.0,
                                    ],
                                    fee,
                                    &input,
                                    zero,
                                    stable,
                                )
                                .unwrap()
                            };
                            let (out, next_pool) = (&expected_quote.0, &expected_quote.1);
                            assert_eq!(got.amount_out, out.clone());
                            let pubq = quote_exact_in(&p, &amount(input.clone()), zero).unwrap();
                            assert_eq!(pubq.next_pool.reserve0.0, next_pool.reserve0.0);
                            assert_eq!(pubq.next_pool.reserve1.0, next_pool.reserve1.0);
                            in_ok += 1;
                        }
                        if out_ok < 200 {
                            let target = expected_quote.0.clone();
                            let expected_out = aero_out_reference(&p, &target, zero, velo).unwrap();
                            let got = exact_out::quote_exact_out(&p, &amount(target.clone()), zero)
                                .unwrap();
                            assert_eq!(got.amount_in.0, expected_out.0);
                            assert_eq!(got.next_pool, expected_out.1);
                            let replay =
                                quote_exact_in(&p, &amount(expected_out.0.clone()), zero).unwrap();
                            assert!(replay.amount_out.0 >= target);
                            if expected_out.0 > N::one() {
                                let previous =
                                    quote_exact_in(&p, &amount(&expected_out.0 - 1u8), zero)
                                        .map(|q| q.amount_out.0)
                                        .unwrap_or_else(|_| N::zero());
                                assert!(previous < target, "exact-out input is not minimal");
                            }
                            out_ok += 1;
                        }
                    }
                    Err(code) => {
                        let got = quote_exact_in(&p, &amount(input.clone()), zero);
                        assert_eq!(got.unwrap_err().0, code);
                    }
                }
            }
            assert_eq!((in_ok, out_ok), (200, 200), "{protocol} zero={zero}");
            eprintln!("profile={protocol} direction={zero} exact_in_success={in_ok} exact_out_success={out_ok}");
        }
    }
}

#[test]
fn aerodrome_exact_out_accepts_independent_log_targets() {
    let precision_pairs = [(6u32, 18u32), (8, 18), (18, 18), (18, 6), (0, 18), (6, 6)];
    for protocol in [
        "aerodrome-v2-volatile",
        "aerodrome-v2-stable",
        "velodrome-v2-volatile",
        "velodrome-v2-stable",
    ] {
        for zero in [true, false] {
            for (d0, d1) in precision_pairs {
                let mut r = Rng(0xe0_0000
                    ^ protocol.as_bytes()[0] as u64
                    ^ zero as u64
                    ^ d0 as u64
                    ^ d1 as u64);
                let r0 = N::from(1_000_003u64) * N::from(10u8).pow(d0);
                let r1 = N::from(2_000_009u64) * N::from(10u8).pow(d1);
                let pool = aero_pool(protocol, r0, r1, d0, d1, 0, None);
                let reserve_out = if zero {
                    &pool.reserve1.0
                } else {
                    &pool.reserve0.0
                };
                let mut successes = 0usize;
                for _ in 0..100 {
                    let (rr, target) = log_target(r, reserve_out);
                    r = rr;
                    let expected = aero_fixed_out_reference(&pool, &target, zero);
                    let actual = exact_out::quote_exact_out(&pool, &amount(target.clone()), zero);
                    match (expected, actual) {
                        (Ok((input, next)), Ok(got)) => {
                            assert_eq!(got.amount_out.0, target);
                            assert_eq!(got.amount_in.0, input);
                            assert_eq!(got.next_pool, next);
                            if let Ok(replay) = quote_exact_in(&pool, &amount(input.clone()), zero)
                            {
                                assert!(replay.amount_out.0 >= target);
                            }
                            if input > N::one() {
                                let previous = quote_exact_in(&pool, &amount(&input - 1u8), zero)
                                    .map(|q| q.amount_out.0)
                                    .unwrap_or_else(|_| N::zero());
                                assert!(previous < target, "ExactOut was not minimal");
                            }
                            successes += 1;
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("independent target mismatch {expected:?} {actual:?}")
                        }
                    }
                }
                assert_eq!(successes, 100, "{protocol} zero={zero} d0={d0} d1={d1}");
                for target in [
                    N::one(),
                    reserve_out - 1u8,
                    reserve_out.clone(),
                    reserve_out + 1u8,
                ] {
                    let expected = aero_fixed_out_reference(&pool, &target, zero);
                    let actual = exact_out::quote_exact_out(&pool, &amount(target.clone()), zero);
                    match (expected, actual) {
                        (Ok((input, _)), Ok(got)) => assert_eq!(got.amount_in.0, input),
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("boundary target mismatch {expected:?} {actual:?}")
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn aerodrome_raw_balance_exact_out_pair_settlement_random() {
    let mut r = Rng(0x7a90_0001);
    let profiles = [
        "aerodrome-v2-volatile",
        "aerodrome-v2-stable",
        "velodrome-v2-volatile",
        "velodrome-v2-stable",
    ];
    for protocol in profiles {
        for zero in [true, false] {
            for mode in 0..5u8 {
                let mut samples = 0usize;
                let mut successes = 0usize;
                while samples < 50 {
                    let (rr, e0) = r.range(0, 6);
                    let (rr, e1) = rr.range(0, 6);
                    let (rr, m0) = rr.range(1_000, 9_999);
                    let (rr, m1) = rr.range(1_000, 9_999);
                    let (rr, d0) = rr.range(0, 18);
                    let (rr, d1) = rr.range(0, 18);
                    let (rr, fee) = rr.range(0, 300);
                    let (rr, donation0) = rr.range(0, 10);
                    let (rr, donation1) = rr.range(0, 10);
                    let (rr, target_seed) = rr.next();
                    r = rr;
                    let r0 = N::from(m0) * N::from(10u8).pow(e0 as u32 + d0 as u32);
                    let r1 = N::from(m1) * N::from(10u8).pow(e1 as u32 + d1 as u32);
                    let mut raw0 = r0.clone();
                    let mut raw1 = r1.clone();
                    if mode == 1 || mode == 3 {
                        raw0 += &r0 * donation0 / 100u64;
                    }
                    if mode == 2 || mode == 3 {
                        raw1 += &r1 * donation1 / 100u64;
                    }
                    if mode == 4 {
                        raw0 = (&r0 - (&r0 * (donation0 + 1) / 100u64)).max(N::one());
                        raw1 = (&r1 - (&r1 * (donation1 + 1) / 100u64)).max(N::one());
                    }
                    let p = aero_pool(
                        protocol,
                        r0.clone(),
                        r1.clone(),
                        d0 as u32,
                        d1 as u32,
                        fee,
                        Some([raw0.clone(), raw1.clone()]),
                    );
                    p.validate().unwrap();
                    let reserve_out = if zero { &r1 } else { &r0 };
                    let (_, random_target) = log_target(Rng(target_seed), reserve_out);
                    let target = random_target;
                    let expected = aero_raw_fixed_out_reference(&p, &target, zero);
                    let actual = exact_out::quote_exact_out(&p, &amount(target.clone()), zero);
                    match (expected, actual) {
                        (Ok((input, next)), Ok(got)) => {
                            assert_eq!(got.amount_in.0, input);
                            assert_eq!(got.amount_out.0, target);
                            assert_eq!(got.next_pool, next);
                            assert!(aero_raw_gross_reaches(&p, &target, zero, &input).unwrap());
                            if input > N::one() {
                                assert!(!aero_raw_gross_reaches(
                                    &p,
                                    &target,
                                    zero,
                                    &(&input - 1u8),
                                )
                                .unwrap());
                            }
                            successes += 1;
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("raw exact-out mismatch {expected:?} {actual:?}")
                        }
                    }
                    samples += 1;
                }
                assert_eq!(samples, 50);
                assert!(
                    successes >= 10,
                    "{protocol} zero={zero} mode={mode} successes={successes}"
                );
            }
            let (rr, a) = r.range(100_000, 900_000);
            let (rr, b) = rr.range(100_001, 900_001);
            r = rr;
            let p = aero_pool(
                protocol,
                N::from(a),
                N::from(b),
                6,
                8,
                30,
                Some([N::from(a), N::from(b)]),
            );
            p.validate().unwrap();
            let reserve_out = if zero { &p.reserve1.0 } else { &p.reserve0.0 };
            let raw_out = if zero {
                &p.stable.as_ref().unwrap().raw_balance1.as_ref().unwrap().0
            } else {
                &p.stable.as_ref().unwrap().raw_balance0.as_ref().unwrap().0
            };
            for target in [
                reserve_out.clone(),
                raw_out.clone(),
                reserve_out + 1u8,
                raw_out + 1u8,
                if raw_out > &N::one() {
                    raw_out - 1u8
                } else {
                    N::one()
                },
            ] {
                let expected = aero_raw_fixed_out_reference(&p, &target, zero);
                let actual = exact_out::quote_exact_out(&p, &amount(target), zero);
                match (expected, actual) {
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (Ok((input, _)), Ok(got)) => assert_eq!(got.amount_in.0, input),
                    (expected, actual) => panic!("raw boundary mismatch {expected:?} {actual:?}"),
                }
            }
        }
    }
}

#[test]
fn aerodrome_donated_balances_use_pair_settlement() {
    let mut r = Rng(0xd0d0_0001);
    for velo in [false, true] {
        for zero in [true, false] {
            for _ in 0..40 {
                let (rr, d0) = r.range(6, 18);
                let (rr, d1) = rr.range(6, 18);
                let (rr, a) = rr.range(10_000, 100_000);
                let (rr, b) = rr.range(10_000, 100_000);
                let (rr, fee) = rr.pick(3);
                r = rr;
                let r0 = N::from(a) * N::from(10u8).pow(d0 as u32);
                let r1 = N::from(b) * N::from(10u8).pow(d1 as u32);
                let protocol = if velo {
                    "velodrome-v2-volatile"
                } else {
                    "aerodrome-v2-volatile"
                };
                let p = aero_pool(
                    protocol,
                    r0.clone(),
                    r1.clone(),
                    d0 as u32,
                    d1 as u32,
                    [0, 30, 300][fee as usize],
                    Some([r0.clone() + 17u64, r1.clone() + 23u64]),
                );
                let base = if zero { &p.reserve0.0 } else { &p.reserve1.0 };
                let input = (base / 1000u64).max(N::one());
                let expected = aero_reference(&p, &input, zero, velo).unwrap();
                let got = quote_exact_in(&p, &amount(input.clone()), zero).unwrap();
                assert_eq!(got.amount_out.0, expected.0);
                assert_eq!(got.next_pool, expected.1);
                assert_ne!(got.next_pool.reserve0, p.reserve0);
                assert_ne!(got.next_pool.reserve1, p.reserve1);
            }
        }
    }
}

#[test]
fn stable_extreme_imbalance_keeps_independent_k_monotone() {
    for protocol in ["aerodrome-v2-stable", "velodrome-v2-stable"] {
        for zero in [true, false] {
            let d0 = 6u32;
            let d1 = 18u32;
            let r0 = N::from(10u8).pow(d0) * 2u8;
            let r1 = N::from(10u8).pow(d1) * 2_000_001u64;
            let p = aero_pool(protocol, r0.clone(), r1.clone(), d0, d1, 30, None);
            let input = if zero { &r0 / 100u64 } else { &r1 / 100u64 };
            let model = aero_reference(&p, &input, zero, protocol.starts_with("velo")).unwrap();
            let got = quote_exact_in(&p, &amount(input.clone()), zero).unwrap();
            assert_eq!(got.amount_out.0, model.0);
            assert_eq!(got.next_pool, model.1);
            let s = p.stable.as_ref().unwrap();
            let before = aero_k(&p.reserve0.0, &p.reserve1.0, [&s.rate0.0, &s.rate1.0]);
            let after = aero_k(
                &got.next_pool.reserve0.0,
                &got.next_pool.reserve1.0,
                [&s.rate0.0, &s.rate1.0],
            );
            assert!(after >= before, "stable invariant decreased");
        }
    }
}

#[test]
fn stable_random_decimals_imbalance_fee_and_donations() {
    let mut r = Rng(0x51ab_1e00);
    for protocol in ["aerodrome-v2-stable", "velodrome-v2-stable"] {
        for zero in [true, false] {
            let mut successes = 0usize;
            for sample in 0..120 {
                let (rr, d0) = r.range(0, 18);
                let (rr, d1) = rr.range(0, 18);
                let (rr, m0) = rr.range(1_000, 9_999);
                let (rr, m1) = rr.range(1_000, 9_999);
                let (rr, fee) = rr.range(0, 300);
                let (rr, rem0) = rr.range(0, 999);
                let (rr, rem1) = rr.range(0, 999);
                r = rr;
                let unit0 = N::from(10u8).pow(d0 as u32);
                let unit1 = N::from(10u8).pow(d1 as u32);
                let (e0, e1) = if sample % 2 == 0 { (0, 6) } else { (6, 0) };
                let r0 = N::from(m0) * N::from(10u8).pow(e0 as u32) * &unit0 + rem0;
                let r1 = N::from(m1) * N::from(10u8).pow(e1 as u32) * &unit1 + rem1;
                let donation0 = &r0 * (rem0 % 11) / 100u64;
                let donation1 = &r1 * (rem1 % 11) / 100u64;
                let p = aero_pool(
                    protocol,
                    r0.clone(),
                    r1.clone(),
                    d0 as u32,
                    d1 as u32,
                    fee,
                    Some([&r0 + &donation0, &r1 + &donation1]),
                );
                let rin = if zero { &r0 } else { &r1 };
                let input = (rin / 100_000u64).max(N::one());
                let expected = aero_reference(&p, &input, zero, protocol.starts_with("velo"));
                let actual = quote_exact_in(&p, &amount(input.clone()), zero);
                match (expected, actual) {
                    (Ok((out, next)), Ok(got)) => {
                        assert_eq!(got.amount_out.0, out);
                        assert_eq!(got.next_pool, next);
                        let before = aero_k(
                            &r0,
                            &r1,
                            [
                                &p.stable.as_ref().unwrap().rate0.0,
                                &p.stable.as_ref().unwrap().rate1.0,
                            ],
                        );
                        let after = aero_k(
                            &next.reserve0.0,
                            &next.reserve1.0,
                            [
                                &p.stable.as_ref().unwrap().rate0.0,
                                &p.stable.as_ref().unwrap().rate1.0,
                            ],
                        );
                        assert!(after >= before, "stable K decreased");
                        successes += 1;
                    }
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (expected, actual) => panic!("stable random mismatch {expected:?} {actual:?}"),
                }
            }
            assert!(
                successes >= 100,
                "{protocol} zero={zero} successes={successes}"
            );
        }
    }
    // The fee boundary is a parameter error independently of pool shape.
    for protocol in ["aerodrome-v2-stable", "velodrome-v2-stable"] {
        let p = aero_pool(
            protocol,
            N::from(1_000_001u64),
            N::from(2_000_003u64),
            0,
            18,
            301,
            None,
        );
        let got = quote_exact_in(&p, &amount(N::from(7u64)), true).unwrap_err();
        assert_eq!(got.0, "AERO_FEE_RANGE");
    }
}

#[test]
fn stable_newton_adjacent_integer_rounding_catches_y_plus_one() {
    // This normalized state lands in the contract's dy==0, y+1 branch.
    let r0 = N::from(9_254_200_000_000_000u64);
    let r1: N = "7316760000000000000000".parse().unwrap();
    let input = N::from(269_573_829_706u64);
    for protocol in ["aerodrome-v2-stable", "velodrome-v2-stable"] {
        let p = aero_pool(protocol, r0.clone(), r1.clone(), 18, 18, 0, None);
        let expected = aero_reference(&p, &input, true, protocol.starts_with("velo"));
        let actual = quote_exact_in(&p, &amount(input.clone()), true);
        match (expected, actual) {
            (Ok((out, next)), Ok(got)) => {
                assert_eq!(got.amount_out.0, out);
                assert_eq!(got.next_pool, next);
            }
            (Err(code), Err(got)) => assert_eq!(got.0, code),
            (expected, actual) => panic!("adjacent Newton mismatch {expected:?} {actual:?}"),
        }
    }
}

#[test]
fn velodrome_aerodrome_y_plus_one_precision_search() {
    // These are non-integral normalized reserves found by an independent
    // Solidity-shaped search.  The two profiles intentionally differ by one
    // output unit because their dy==0 check uses different k definitions.
    let fixed: &[(&str, &str, u32, u32, &str, &str, &str)] = &[
        (
            "214736",
            "4207946717572808192",
            6,
            18,
            "13151",
            "83168205231080003",
            "83168205231080002",
        ),
        (
            "78058",
            "4649156359215167488",
            6,
            18,
            "77",
            "1528858923966504",
            "1528858923966503",
        ),
        (
            "9520791",
            "13352025014831898624",
            8,
            18,
            "70942",
            "33003911913055911",
            "33003911913055910",
        ),
        (
            "168101",
            "7944888827863897088",
            6,
            18,
            "42213",
            "572602000930302906",
            "572602000930302905",
        ),
        (
            "5750711",
            "4341671560568988672",
            8,
            18,
            "1974",
            "496895599615125",
            "496895599615124",
        ),
        (
            "172857",
            "7655527622442818560",
            6,
            18,
            "30",
            "443432960114390",
            "443432960114389",
        ),
        (
            "102451",
            "2870291212540915200",
            6,
            18,
            "1693",
            "15692662065266226",
            "15692662065266225",
        ),
        (
            "52554",
            "4850128371874140160",
            6,
            18,
            "2",
            "61543350160963",
            "61543350160962",
        ),
        (
            "9112417",
            "7776906706915512320",
            8,
            18,
            "26317",
            "7475028128771050",
            "7475028128771049",
        ),
        (
            "2510562",
            "14845121957445699584",
            8,
            18,
            "41",
            "80811655697700",
            "80811655697699",
        ),
        (
            "54270",
            "8706512044930627584",
            6,
            18,
            "8",
            "427814441456267",
            "427814441456266",
        ),
        (
            "2733810",
            "15669997245802446848",
            8,
            18,
            "2534508",
            "3077874681465506730",
            "3077874681465506729",
        ),
        (
            "7116382",
            "2196415793909001216",
            8,
            18,
            "1155347",
            "107790407366674650",
            "107790407366674649",
        ),
        (
            "88778",
            "8855443967568890880",
            6,
            18,
            "29",
            "964280944343505",
            "964280944343504",
        ),
        (
            "164013",
            "12889859115497953280",
            6,
            18,
            "6",
            "157244971032663",
            "157244971032662",
        ),
        (
            "23173",
            "6778780406296862720",
            6,
            18,
            "6",
            "584975773019379",
            "584975773019378",
        ),
        (
            "10178287",
            "29779631871197093888",
            8,
            18,
            "130902",
            "126584605543460271",
            "126584605543460270",
        ),
        (
            "91717",
            "6655953593930406912",
            6,
            18,
            "2",
            "48404162640312",
            "48404162640311",
        ),
        (
            "3037717",
            "8782940299611390976",
            8,
            18,
            "4644",
            "4471313563388264",
            "4471313563388263",
        ),
        (
            "6193462",
            "5388816797602097152",
            8,
            18,
            "947569",
            "249854366778851269",
            "249854366778851268",
        ),
        (
            "16088203",
            "17432694137077852160",
            8,
            18,
            "290002",
            "103528465362023816",
            "103528465362023815",
        ),
        (
            "9027885",
            "5986070617207097344",
            8,
            18,
            "17895",
            "3952362701084585",
            "3952362701084584",
        ),
        (
            "80398",
            "9033718472907143168",
            6,
            18,
            "35978",
            "1048112403413745956",
            "1048112403413745955",
        ),
        (
            "7564088",
            "13102545106837884928",
            8,
            18,
            "114",
            "65828948711545",
            "65828948711544",
        ),
        (
            "10187147",
            "2894867348114788864",
            8,
            18,
            "4077345",
            "308837961605489917",
            "308837961605489916",
        ),
        (
            "4065388",
            "6872298069783597056",
            8,
            18,
            "300360",
            "161378411097310104",
            "161378411097310103",
        ),
        (
            "68228",
            "14217066363487266816",
            6,
            18,
            "1",
            "69462198255960",
            "69462198255959",
        ),
        (
            "6964183",
            "5977381325070930944",
            8,
            18,
            "1724",
            "493335474149678",
            "493335474149677",
        ),
        (
            "9687470",
            "2322108870817510400",
            8,
            18,
            "1373",
            "110202280642902",
            "110202280642901",
        ),
        (
            "6051271",
            "10472078212291786752",
            8,
            18,
            "5427948",
            "2013011016138179921",
            "2013011016138179920",
        ),
        (
            "8088908",
            "6927648887622344704",
            8,
            18,
            "23691",
            "6752578266943051",
            "6752578266943050",
        ),
        (
            "9549431",
            "4317053595586579456",
            8,
            18,
            "84087",
            "12613920107575800",
            "12613920107575799",
        ),
        (
            "248506",
            "2887634324975605248",
            6,
            18,
            "10235",
            "39385963842762877",
            "39385963842762876",
        ),
        (
            "20614316",
            "3819667555200569856",
            8,
            18,
            "3109",
            "193495082428842",
            "193495082428841",
        ),
        (
            "55176",
            "4914042694086602752",
            6,
            18,
            "1",
            "29696699912485",
            "29696699912484",
        ),
        (
            "79513",
            "12492072111762843648",
            6,
            18,
            "6",
            "314232725947589",
            "314232725947588",
        ),
        (
            "9547327",
            "3328245993969847296",
            8,
            18,
            "28012",
            "3255839903167496",
            "3255839903167495",
        ),
        (
            "41922",
            "8108111104832163840",
            6,
            18,
            "173",
            "11123489109875142",
            "11123489109875141",
        ),
        (
            "8143276",
            "4999006438000157696",
            8,
            18,
            "227",
            "46482369907006",
            "46482369907005",
        ),
        (
            "119816",
            "10240122980030267392",
            6,
            18,
            "23",
            "655390157240633",
            "655390157240632",
        ),
    ];
    let mut forward_differences = 0usize;
    let mut reverse_differences = 0usize;
    for (r0s, r1s, d0, d1, ins, expected_aero, expected_velo) in fixed {
        let r0: N = r0s.parse().unwrap();
        let r1: N = r1s.parse().unwrap();
        let input: N = ins.parse().unwrap();
        let mut forward_outputs = [None, None];
        for (idx, (protocol, velo, expected_out)) in [
            ("aerodrome-v2-stable", false, *expected_aero),
            ("velodrome-v2-stable", true, *expected_velo),
        ]
        .into_iter()
        .enumerate()
        {
            let p = aero_pool(
                protocol,
                r0.clone(),
                r1.clone(),
                *d0,
                *d1,
                0,
                Some([r0.clone() + (&r0 / 10u8), r1.clone()]),
            );
            match (
                aero_reference(&p, &input, true, velo),
                quote_exact_in(&p, &amount(input.clone()), true),
            ) {
                (Ok((out, next)), Ok(got)) => {
                    assert_eq!(out.to_string(), expected_out);
                    assert_eq!(got.amount_out.0, out);
                    assert_eq!(got.next_pool, next);
                    forward_outputs[idx] = Some(out);
                }
                (Err(code), Err(got)) => {
                    assert_eq!(got.0, code)
                }
                (expected, actual) => panic!("fixed precision mismatch {expected:?} {actual:?}"),
            }
        }
        if let (Some(aero), Some(velo)) = (&forward_outputs[0], &forward_outputs[1]) {
            assert_ne!(aero, velo);
            forward_differences += 1;
        }

        // Reverse the token order and decimal order while preserving the
        // human-sized input amount.  The reference receives the swapped
        // [dec0, dec1] pair in that order, so this exercises the opposite
        // direction without reusing the forward output as a target.
        // Swap labels and decimals, then trade from token1 to token0.  The
        // low-decimal input remains the same raw amount, so this is the
        // opposite direction with the same independent y+1 witness.
        let candidates = [input.clone()];
        for reverse_input in candidates {
            if reverse_input.is_zero() || reverse_input >= r1 {
                continue;
            }
            let mut reverse_outputs = [None, None];
            for (idx, (protocol, velo)) in [
                ("aerodrome-v2-stable", false),
                ("velodrome-v2-stable", true),
            ]
            .into_iter()
            .enumerate()
            {
                let p = aero_pool(
                    protocol,
                    r1.clone(),
                    r0.clone(),
                    *d1,
                    *d0,
                    0,
                    Some([r1.clone(), r0.clone() + (&r0 / 10u8)]),
                );
                match (
                    aero_reference(&p, &reverse_input, false, velo),
                    quote_exact_in(&p, &amount(reverse_input.clone()), false),
                ) {
                    (Ok((out, next)), Ok(got)) => {
                        assert_eq!(got.amount_out.0, out);
                        assert_eq!(got.next_pool, next);
                        reverse_outputs[idx] = Some(out);
                    }
                    (Err(code), Err(got)) => assert_eq!(got.0, code),
                    (expected, actual) => {
                        panic!("reverse precision mismatch {expected:?} {actual:?}")
                    }
                }
            }
            if let (Some(aero), Some(velo)) = (&reverse_outputs[0], &reverse_outputs[1]) {
                if aero != velo {
                    reverse_differences += 1;
                    break;
                }
            }
        }
    }
    // Fixed seed, non-integral raw reserves, six-to-eight decimal input and
    // eighteen decimal output.  Human reserve magnitudes span 10^-3..10^8
    // and each input is between 10^-5 and one reserve unit.
    let mut r = Rng(0x6a11_0001);
    let mut random_forward_differences = 0usize;
    let mut random_reverse_differences = 0usize;
    // This conservative independent bound covers every checked intermediate
    // in the cubic calculation before accepting a production overflow error.
    let overflow_possible = |p: &Pool, input: &N| {
        let s = p.stable.as_ref().unwrap();
        let x = (&p.reserve0.0 * WAD) / &s.rate0.0;
        let y = (&p.reserve1.0 * WAD) / &s.rate1.0;
        let dx0 = (input * WAD) / &s.rate0.0;
        let dx1 = (input * WAD) / &s.rate1.0;
        x.bits() > 80 || y.bits() > 80 || dx0.bits() > 80 || dx1.bits() > 80
    };
    for _ in 0..2_000 {
        let (r1, mantissa0) = r.range(1, 999);
        let (r2, exp0) = r1.range(0, 11);
        let (r3, rem0) = r2.range(1, 999_999_999_999_999_999);
        let (r4, mantissa1) = r3.range(1, 999);
        let (r5, exp1) = r4.range(0, 11);
        let (r6, rem1) = r5.range(1, 999_999_999_999_999_999);
        let (r7, decimal_pick) = r6.pick(2);
        let (r8, numerator) = r7.range(1, 100_000);
        r = r8;
        let d0 = if decimal_pick == 0 { 6u32 } else { 8u32 };
        let d1 = 18u32;
        let base0 = N::from(mantissa0) * N::from(10u8).pow(exp0 as u32 + d0 - 3);
        let base1 = N::from(mantissa1) * N::from(10u8).pow(exp1 as u32 + d1 - 3);
        let r0 = base0 + N::from(rem0);
        let r1 = base1 + N::from(rem1);
        let reserve_in = &r0;
        let mut input = reserve_in * N::from(numerator) / 100_000u64;
        if input.is_zero() {
            input = N::one();
        }
        if input >= *reserve_in {
            input = reserve_in - 1u8;
        }
        let mut outputs = [None, None];
        for (idx, (protocol, velo)) in [
            ("aerodrome-v2-stable", false),
            ("velodrome-v2-stable", true),
        ]
        .into_iter()
        .enumerate()
        {
            let p = aero_pool(
                protocol,
                r0.clone(),
                r1.clone(),
                d0,
                d1,
                0,
                Some([r0.clone() + (&r0 / 10u8), r1.clone()]),
            );
            match (
                aero_reference(&p, &input, true, velo),
                quote_exact_in(&p, &amount(input.clone()), true),
            ) {
                (Ok((out, next)), Ok(got)) => {
                    assert_eq!(got.amount_out.0, out);
                    assert_eq!(got.next_pool, next);
                    outputs[idx] = Some(out);
                }
                (Ok((_out, _next)), Err(got)) if got.0 == "AERO_UINT256_OVERFLOW" => {
                    assert!(overflow_possible(&p, &input));
                    let _ = got;
                }
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => panic!("random precision mismatch {expected:?} {actual:?}"),
            }
        }
        if let (Some(aero), Some(velo)) = (&outputs[0], &outputs[1]) {
            if aero != velo {
                random_forward_differences += 1;
            }
        }
        let reverse_input = input.clone();
        let mut reverse_outputs = [None, None];
        for (idx, (protocol, velo)) in [
            ("aerodrome-v2-stable", false),
            ("velodrome-v2-stable", true),
        ]
        .into_iter()
        .enumerate()
        {
            let p = aero_pool(
                protocol,
                r1.clone(),
                r0.clone(),
                d1,
                d0,
                0,
                Some([r1.clone(), r0.clone() + (&r0 / 10u8)]),
            );
            match (
                aero_reference(&p, &reverse_input, false, velo),
                quote_exact_in(&p, &amount(reverse_input.clone()), false),
            ) {
                (Ok((out, next)), Ok(got)) => {
                    assert_eq!(got.amount_out.0, out);
                    assert_eq!(got.next_pool, next);
                    reverse_outputs[idx] = Some(out);
                }
                (Ok((_out, _next)), Err(got)) if got.0 == "AERO_UINT256_OVERFLOW" => {
                    assert!(overflow_possible(&p, &reverse_input));
                    let _ = got;
                }
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => {
                    panic!("random reverse precision mismatch {expected:?} {actual:?}")
                }
            }
        }
        if let (Some(aero), Some(velo)) = (&reverse_outputs[0], &reverse_outputs[1]) {
            if aero != velo {
                random_reverse_differences += 1;
            }
        }
        if random_forward_differences >= 20 && random_reverse_differences >= 20 {
            break;
        }
    }
    // A second seeded pass selects a witness index and an independent raw
    // donation percentage.  The reserve and input remain non-integral while
    // the randomized balance state exercises the distinct profile outputs.
    for _ in 0..64 {
        let (rr, index) = r.pick(fixed.len() as u64);
        let (rr, donation_pct) = rr.range(1, 10);
        r = rr;
        let (r0s, r1s, d0, d1, ins, _, _) = fixed[index as usize];
        let r0: N = r0s.parse().unwrap();
        let r1: N = r1s.parse().unwrap();
        let input: N = ins.parse().unwrap();
        let mut outputs = [None, None];
        for (idx, (protocol, velo)) in [
            ("aerodrome-v2-stable", false),
            ("velodrome-v2-stable", true),
        ]
        .into_iter()
        .enumerate()
        {
            let p = aero_pool(
                protocol,
                r0.clone(),
                r1.clone(),
                d0,
                d1,
                0,
                Some([r0.clone() + (&r0 * donation_pct / 100u64), r1.clone()]),
            );
            match (
                aero_reference(&p, &input, true, velo),
                quote_exact_in(&p, &amount(input.clone()), true),
            ) {
                (Ok((out, next)), Ok(got)) => {
                    assert_eq!(got.amount_out.0, out);
                    assert_eq!(got.next_pool, next);
                    outputs[idx] = Some(out);
                }
                (Err(code), Err(got)) => assert_eq!(got.0, code),
                (expected, actual) => panic!("seeded precision mismatch {expected:?} {actual:?}"),
            }
        }
        if let (Some(aero), Some(velo)) = (&outputs[0], &outputs[1]) {
            if aero != velo {
                random_forward_differences += 1;
                break;
            }
        }
    }
    assert!(
        forward_differences >= 20,
        "forward differences={forward_differences}"
    );
    assert!(
        reverse_differences >= 20,
        "reverse differences={reverse_differences}"
    );
    assert!(
        random_forward_differences + random_reverse_differences >= 1,
        "seeded random search found no precision difference"
    );
}

#[test]
fn aerodrome_velodrome_continuous_random_sequences() {
    let mut r = Rng(0x4c1f_0000);
    for protocol in [
        "aerodrome-v2-volatile",
        "aerodrome-v2-stable",
        "velodrome-v2-volatile",
        "velodrome-v2-stable",
    ] {
        for group in 0..50 {
            let (rr, d0) = r.range(0, 18);
            let (rr, d1) = rr.range(0, 18);
            let (rr, a) = rr.range(1_000_000, 9_000_000);
            let (rr, b) = rr.range(1_000_000, 9_000_000);
            let (rr, fee) = rr.range(0, 300);
            r = rr;
            let mut pool = aero_pool(
                protocol,
                N::from(a) * N::from(10u8).pow(d0 as u32),
                N::from(b) * N::from(10u8).pow(d1 as u32),
                d0 as u32,
                d1 as u32,
                fee,
                None,
            );
            let mut successes = 0usize;
            let mut attempts = 0usize;
            while attempts < 6 {
                let (rr, zero_bit) = r.pick(2);
                let (rr, mode) = rr.pick(2);
                let (rr, divisor) = rr.range(10_000, 100_000);
                r = rr;
                let zero = zero_bit == 0;
                let reserve_in = if zero {
                    &pool.reserve0.0
                } else {
                    &pool.reserve1.0
                };
                let reserve_out = if zero {
                    &pool.reserve1.0
                } else {
                    &pool.reserve0.0
                };
                let input = (reserve_in / divisor).max(N::one());
                if mode == 0 {
                    let expected =
                        aero_reference(&pool, &input, zero, protocol.starts_with("velo"));
                    let actual = quote_exact_in(&pool, &amount(input), zero);
                    match (expected, actual) {
                        (Ok((out, next)), Ok(got)) => {
                            assert_eq!(got.amount_out.0, out);
                            assert_eq!(got.next_pool, next);
                            pool = got.next_pool;
                            successes += 1;
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("continuous exact-in mismatch {expected:?} {actual:?}")
                        }
                    }
                } else {
                    let target = (reserve_out / divisor).max(N::one());
                    let expected = aero_fixed_out_reference(&pool, &target, zero);
                    let actual = exact_out::quote_exact_out(&pool, &amount(target.clone()), zero);
                    match (expected, actual) {
                        (Ok((input, next)), Ok(got)) => {
                            assert_eq!(got.amount_in.0, input);
                            assert_eq!(got.amount_out.0, target);
                            assert_eq!(got.next_pool, next);
                            pool = got.next_pool;
                            successes += 1;
                        }
                        (Err(code), Err(got)) => assert_eq!(got.0, code),
                        (expected, actual) => {
                            panic!("continuous exact-out mismatch {expected:?} {actual:?}")
                        }
                    }
                }
                attempts += 1;
            }
            assert!(
                successes >= 3,
                "{protocol} group={group} successes={successes}"
            );
        }
    }
}

#[test]
fn v2_complete_continuous_sequences_update_every_field() {
    let mut r = Rng(0x5e9u64);
    for group in 0..100u64 {
        let (rr, a) = r.range(1, 1000);
        let (rr, b) = rr.range(1, 1000);
        r = rr;
        let mut pool = complete_pool(
            N::from(a) * 1_000_000_000u64,
            N::from(b) * 1_000_000_000u64,
            N::from(a) * 1_000_000_000u64,
            N::from(b) * 1_000_000_000u64,
            100,
            (N::one() << 256usize) - 17u8,
            N::from(11u8),
            1,
            false,
        );
        for step in 0..4u64 {
            let (rr, direction) = r.pick(2);
            r = rr;
            let reserve_in = if direction == 0 {
                &pool.reserve0.0
            } else {
                &pool.reserve1.0
            };
            let input = (reserve_in / 1000u64).max(N::one());
            let timestamp = 10 + group * 4 + step;
            let expected = v2_state_reference(&pool, &input, direction == 0, timestamp).unwrap();
            let got = xone_protocol_math::v2_complete::quote_exact_in_at(
                &pool,
                &amount(input.clone()),
                direction == 0,
                timestamp,
            )
            .unwrap();
            assert_eq!(got.amount_out.0, expected.0);
            assert_eq!(got.next_pool, expected.1);
            pool = got.next_pool;
        }
    }
}

#[test]
fn v2_rejection_codes_are_checked_without_silent_skips() {
    let mut r = Rng(0xdec0de_001);
    for _ in 0..10 {
        let (rr, a) = r.range(1_000, 100_000);
        let (rr, b) = rr.range(1_001, 100_001);
        r = rr;
        let p = generic_pool("uniswap-v2", 3, 1000, N::from(a), N::from(b));
        assert_eq!(
            quote_exact_in(&p, &Amount::zero(), true).unwrap_err().0,
            "ZERO_INPUT"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(1_000, 100_000);
        let (rr, b) = rr.range(1_001, 100_001);
        r = rr;
        let p = generic_pool("uniswap-v2", 3, 1000, N::from(a), N::from(b));
        assert_eq!(
            exact_out::quote_exact_out(&p, &amount(&p.reserve1.0 + 1u8), true)
                .unwrap_err()
                .0,
            "EXACT_OUT_LIQUIDITY_BOUND"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(1_000, 100_000);
        let (rr, b) = rr.range(1_001, 100_001);
        r = rr;
        let p = generic_pool("uniswap-v2", 3, 1000, N::from(a), N::from(b));
        assert_eq!(
            exact_out::quote_exact_out(&p, &Amount::zero(), true)
                .unwrap_err()
                .0,
            "EXACT_OUT_ZERO_OUTPUT"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(1_000, 100_000);
        let (rr, b) = rr.range(1_001, 100_001);
        r = rr;
        let mut p = generic_pool("uniswap-v2", 3, 1000, N::from(a), N::from(b));
        p.token_behavior = "fee-on-transfer".into();
        assert_eq!(
            quote_exact_in(&p, &amount(N::one()), true).unwrap_err().0,
            "TOKEN_BEHAVIOR_UNSUPPORTED"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(100_000, 200_000);
        let (rr, b) = rr.range(100_001, 200_001);
        r = rr;
        let p = aero_pool(
            "aerodrome-v2-stable",
            N::from(a),
            N::from(b),
            0,
            0,
            301,
            None,
        );
        assert_eq!(
            quote_exact_in(&p, &amount(N::one()), true).unwrap_err().0,
            "AERO_FEE_RANGE"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(10_000, 100_000);
        let (rr, b) = rr.range(10_001, 100_001);
        let (rr, bank) = rr.range(1_000, 100_000);
        r = rr;
        let p = complete_pool(
            N::from(a),
            N::from(b),
            N::from(a),
            N::from(b),
            10,
            N::one(),
            N::from(2u8),
            bank,
            false,
        );
        assert_eq!(
            xone_protocol_math::v2_complete::quote_exact_in_at(
                &p,
                &amount(N::one()),
                true,
                bank - 1,
            )
            .unwrap_err()
            .0,
            "V2_SWAP_EXECUTION_TIME"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(10_000, 100_000);
        let (rr, b) = rr.range(10_001, 100_001);
        r = rr;
        let p = complete_pool(
            N::from(a),
            N::from(b),
            N::from(a),
            N::from(b),
            10,
            N::one(),
            N::from(2u8),
            1,
            false,
        );
        let s = p.v2.as_ref().unwrap().swap.as_ref().unwrap();
        let actual = xone_protocol_math::v2_complete::settle_swap(
            [&p.reserve0, &p.reserve1],
            s,
            [&amount(N::zero()), &amount(N::one())],
            [&p.reserve0, &p.reserve1],
            20,
        );
        assert_eq!(actual.unwrap_err().0, "V2_SWAP_INVARIANT");
    }
    for _ in 0..10 {
        let (rr, other) = r.range(1_000, 100_000);
        r = rr;
        let p = generic_pool(
            "uniswap-v2",
            3,
            1000,
            (N::one() << 112usize) - 1u8,
            N::from(other),
        );
        assert_eq!(
            quote_exact_in(&p, &amount(N::one()), true).unwrap_err().0,
            "V2_RESERVE_OVERFLOW"
        );
    }
    for _ in 0..10 {
        let (rr, a) = r.range(100_000, 200_000);
        let (rr, b) = rr.range(200_001, 300_001);
        r = rr;
        let p = aero_pool(
            "aerodrome-v2-volatile",
            N::from(a),
            N::from(b),
            0,
            18,
            0,
            None,
        );
        let actual = quote_exact_in(&p, &Amount::zero(), true);
        assert_eq!(actual.unwrap_err().0, "AERO_INPUT_PARAMETERS");
    }
    for _ in 0..10 {
        let (rr, a) = r.range(100, 10_000);
        let (rr, _b) = rr.range(100, 10_000);
        r = rr;
        let p = aero_pool("aerodrome-v2-volatile", N::from(a), N::one(), 0, 0, 0, None);
        let actual = quote_exact_in(&p, &amount(N::one()), true);
        assert_eq!(actual.unwrap_err().0, "INSUFFICIENT_OUTPUT");
    }
}
