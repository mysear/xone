//! Independent randomized differential coverage for Meteora DLMM.
//! The reference below operates on account bytes and never calls protocol-math.
use num_bigint::BigUint;
use num_traits::ToPrimitive;
use xone_domain::{Amount, Pool};
use xone_protocol_math::meteora;

const Q: u128 = 1u128 << 64;
const F: u128 = 1_000_000_000;
const BIN_SIZE: usize = xone_domain::meteora::BIN_SIZE;
const RANDOM_LIQUIDITY_BINS: i32 = 8;

#[derive(Clone)]
struct Rng(u64);
impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 7;
        self.0 ^= self.0 >> 9;
        self.0 ^= self.0 << 8;
        self.0
    }
    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        if hi <= lo {
            lo
        } else {
            lo + self.next() % (hi - lo)
        }
    }
}

fn u16_at(d: &[u8], o: usize) -> u16 {
    u16::from_le_bytes(d[o..o + 2].try_into().unwrap())
}
fn u32_at(d: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn i32_at(d: &[u8], o: usize) -> i32 {
    i32::from_le_bytes(d[o..o + 4].try_into().unwrap())
}
fn u64_at(d: &[u8], o: usize) -> u64 {
    u64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}
fn i64_at(d: &[u8], o: usize) -> i64 {
    i64::from_le_bytes(d[o..o + 8].try_into().unwrap())
}
fn u128_at(d: &[u8], o: usize) -> u128 {
    u128::from_le_bytes(d[o..o + 16].try_into().unwrap())
}
fn put16(d: &mut [u8], o: usize, n: u16) {
    d[o..o + 2].copy_from_slice(&n.to_le_bytes());
}
fn put32(d: &mut [u8], o: usize, n: u32) {
    d[o..o + 4].copy_from_slice(&n.to_le_bytes());
}
fn put64(d: &mut [u8], o: usize, n: u64) {
    d[o..o + 8].copy_from_slice(&n.to_le_bytes());
}
fn put128(d: &mut [u8], o: usize, n: u128) {
    d[o..o + 16].copy_from_slice(&n.to_le_bytes());
}
fn ceil(n: u128, d: u128) -> Result<u128, String> {
    if d == 0 {
        return Err("METEORA_ARITHMETIC".into());
    }
    Ok(n / d + u128::from(!n.is_multiple_of(d)))
}
fn amount_in(out: u64, price: u128, zero: bool) -> Result<u64, String> {
    let (n, d) = if zero {
        (BigUint::from(out) << 64, BigUint::from(price))
    } else {
        (BigUint::from(out) * BigUint::from(price), BigUint::from(Q))
    };
    if d == BigUint::from(0u8) {
        return Err("METEORA_ARITHMETIC".into());
    }
    ((n + &d - BigUint::from(1u8)) / d)
        .to_u64()
        .ok_or_else(|| "METEORA_ARITHMETIC".into())
}
fn amount_out(input: u64, price: u128, zero: bool) -> Result<u64, String> {
    let (n, d) = if zero {
        (
            BigUint::from(input) * BigUint::from(price),
            BigUint::from(Q),
        )
    } else {
        (BigUint::from(input) << 64, BigUint::from(price))
    };
    if d == BigUint::from(0u8) {
        return Err("METEORA_ARITHMETIC".into());
    }
    (n / d).to_u64().ok_or_else(|| "METEORA_ARITHMETIC".into())
}
fn fee_rate(d: &[u8]) -> Result<u128, String> {
    let base = u128::from(u16_at(d, 8))
        .checked_mul(u128::from(u16_at(d, 80)))
        .and_then(|v| v.checked_mul(10))
        .and_then(|v| v.checked_mul(10u128.checked_pow(d[34].into())?))
        .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?;
    let v = u128::from(u32_at(d, 40)) * u128::from(u16_at(d, 80));
    let variable = ceil(
        v.checked_mul(v)
            .and_then(|x| x.checked_mul(u128::from(u32_at(d, 16))))
            .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?,
        100_000_000_000,
    )?;
    Ok(base
        .checked_add(variable)
        .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?
        .min(100_000_000))
}

fn fixtures() -> Vec<Pool> {
    let mut pools = Vec::new();
    for source in [
        include_str!("../../../../test/contracts/meteora-mm.json"),
        include_str!("../../../../test/contracts/meteora-only-y.json"),
    ] {
        let f: serde_json::Value = serde_json::from_str(source).unwrap();
        pools.extend(
            f["cases"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|c| c["steps"].as_array().unwrap())
                .filter_map(|s| {
                    if s["passed"] != true {
                        return None;
                    }
                    let p: Pool = serde_json::from_value(s["pool"].clone()).ok()?;
                    (matches!(
                        p.protocol.as_str(),
                        xone_domain::meteora::PROFILE | xone_domain::meteora::ONLY_Y_PROFILE
                    ) && p.validate().is_ok()
                        && p.meteora.as_ref()?.bin_arrays.len() >= 2)
                        .then_some(p)
                }),
        );
    }
    pools
}

/// Generate a new valid account snapshot. Every call changes reserves, fee
/// parameters, volatility state, timestamp and the populated bin balances.
fn random_pool(base: &Pool, rng: &mut Rng, zero: bool, prefer_boundary: bool) -> Pool {
    let mut p = base.clone();
    let s = p.meteora.as_mut().unwrap();
    let mut pair = hex::decode(&s.pair_data).unwrap();
    let mut arrays: Vec<Vec<u8>> = s
        .bin_arrays
        .iter()
        .map(|a| hex::decode(&a.data).unwrap())
        .collect();
    let initialized_arrays: Vec<i64> = s
        .bin_arrays
        .iter()
        .filter_map(|a| {
            s.array_initialized(&pair, a.index)
                .ok()
                .filter(|v| *v)
                .map(|_| a.index)
        })
        .collect();
    let first = initialized_arrays
        .iter()
        .copied()
        .min()
        .unwrap_or_else(|| s.bin_arrays.first().unwrap().index);
    let last = initialized_arrays
        .iter()
        .copied()
        .max()
        .unwrap_or_else(|| s.bin_arrays.last().unwrap().index);
    let zero_array = initialized_arrays
        .iter()
        .copied()
        .min_by_key(|index| index.unsigned_abs())
        .unwrap_or(last);
    let active_array = if prefer_boundary {
        if zero {
            zero_array
        } else {
            first
        }
    } else {
        zero_array
    };
    let offset = if prefer_boundary {
        if zero {
            0
        } else {
            69
        }
    } else {
        10 + (rng.next() % 31) as i64
    };
    let active = (active_array * 70 + offset) as i32;
    put32(&mut pair, 76, active as u32);
    let timestamp = s.timestamp.saturating_add(rng.range(1, 20_000));
    s.timestamp = timestamp;
    let elapsed = rng.range(0, 2_000);
    put64(&mut pair, 56, timestamp.saturating_sub(elapsed));
    put16(&mut pair, 8, rng.range(500, 8_000) as u16);
    put16(&mut pair, 10, rng.range(30, 600) as u16);
    let decay = rng
        .range(u64::from(u16_at(&pair, 10)), 2_000)
        .min(u64::from(u16::MAX));
    put16(&mut pair, 12, decay as u16);
    put16(&mut pair, 14, rng.range(0, 10_000) as u16);
    put32(&mut pair, 16, rng.range(1, 50_000) as u32);
    put32(&mut pair, 20, rng.range(20_000, 500_000) as u32);
    put16(&mut pair, 32, rng.range(1, 2_500) as u16);
    let volatility_cap = u64::from(u32_at(&pair, 20));
    let volatility = rng.range(0, volatility_cap) as u32;
    let reference_volatility = rng.range(0, volatility_cap) as u32;
    put32(&mut pair, 40, volatility);
    put32(&mut pair, 44, reference_volatility);
    let reference = (active as i64 + rng.range(0, 41) as i64 - 20)
        .clamp(i64::from(i32_at(&pair, 24)), i64::from(i32_at(&pair, 28)));
    put32(&mut pair, 48, reference as u32);
    let mut sum0 = 0u64;
    let mut sum1 = 0u64;
    for raw in &mut arrays {
        for j in 0..70 {
            let o = 56 + j * BIN_SIZE;
            let x = u64_at(raw, o);
            let y = u64_at(raw, o + 8);
            if x > 0 {
                put64(raw, o, x / 2 + rng.range(1, x.saturating_add(1) / 2 + 2));
            }
            if y > 0 {
                put64(
                    raw,
                    o + 8,
                    y / 2 + rng.range(1, y.saturating_add(1) / 2 + 2),
                );
            }
            sum0 = sum0.checked_add(u64_at(raw, o)).unwrap();
            sum1 = sum1.checked_add(u64_at(raw, o + 8)).unwrap();
        }
    }
    // Keep the randomized active bin useful for both quote directions.  The
    // fixtures intentionally have sparse liquidity, while a random active bin
    // may otherwise sit in a long run of empty bins.  Seed a short, random
    // run in the direction being traversed.  This preserves the account-byte
    // reference model and makes the exact-out classes exercise real bins
    // instead of repeatedly discarding states with no local capacity.
    let step = if zero { -1i32 } else { 1i32 };
    for k in 0..RANDOM_LIQUIDITY_BINS {
        let b = match active.checked_add(step * k) {
            Some(v) => v,
            None => break,
        };
        let idx = i64::from(b.div_euclid(70));
        let Some(ai) = s.bin_arrays.iter().position(|a| a.index == idx) else {
            continue;
        };
        let slot = b.rem_euclid(70) as usize;
        let o = 56 + slot * BIN_SIZE;
        // Both sides are populated so the same randomized state remains
        // useful when the test flips direction on the next sample.
        let x = u64_at(&arrays[ai], o).max(rng.range(1_000_000, 5_000_000_000));
        let y = u64_at(&arrays[ai], o + 8).max(rng.range(1_000_000, 5_000_000_000));
        put64(&mut arrays[ai], o, x);
        put64(&mut arrays[ai], o + 8, y);
        if u128_at(&arrays[ai], o + 32) >> 64 == 0 {
            let supply = u128::from(x).saturating_add(u128::from(y)).max(1);
            put128(&mut arrays[ai], o + 32, supply << 64);
        }
    }
    // Keep the account compact enough for hundreds of differential quotes.
    // Empty bins remain represented in each array, while their cached price,
    // supply and balances are cleared.  The seeded run above is the only
    // liquidity used by this randomized state, so validation need not repeat
    // expensive price checks for unrelated fixture bins.
    for (ai, array) in s.bin_arrays.iter().enumerate() {
        let idx = array.index;
        for j in 0..70 {
            let b = idx * 70 + j as i64;
            let keep = (0..RANDOM_LIQUIDITY_BINS).any(|k| active + step * k == b as i32);
            if keep {
                continue;
            }
            let o = 56 + j * BIN_SIZE;
            put64(&mut arrays[ai], o, 0);
            put64(&mut arrays[ai], o + 8, 0);
            put128(&mut arrays[ai], o + 16, 0);
            put128(&mut arrays[ai], o + 32, 0);
            put128(&mut arrays[ai], o + 80, 0);
            put128(&mut arrays[ai], o + 96, 0);
        }
    }
    // Recompute vault backing after seeding the bins.  Protocol fees remain
    // independent and the extra vault headroom below keeps validation valid.
    sum0 = 0;
    sum1 = 0;
    for raw in &arrays {
        for j in 0..70 {
            let o = 56 + j * BIN_SIZE;
            sum0 = sum0.checked_add(u64_at(raw, o)).unwrap();
            sum1 = sum1.checked_add(u64_at(raw, o + 8)).unwrap();
        }
    }
    let fee0 = rng.range(0, 50_000);
    let fee1 = rng.range(0, 50_000);
    put64(&mut pair, 216, fee0);
    put64(&mut pair, 224, fee1);
    s.raw_vault0 = sum0
        .checked_add(fee0)
        .and_then(|v| v.checked_add(rng.range(0, 5_000_000)))
        .unwrap();
    s.raw_vault1 = sum1
        .checked_add(fee1)
        .and_then(|v| v.checked_add(rng.range(0, 5_000_000)))
        .unwrap();
    s.pair_data = hex::encode(pair);
    for (a, raw) in s.bin_arrays.iter_mut().zip(arrays) {
        a.data = hex::encode(raw);
    }
    s.max_steps = 512;
    let raw0 = s.raw_vault0;
    let raw1 = s.raw_vault1;
    p.reserve0 = Amount(raw0.into());
    p.reserve1 = Amount(raw1.into());
    p
}

fn single_bin_pool(base: &Pool, rng: &mut Rng, zero: bool) -> Pool {
    let mut p = random_pool(base, rng, zero, false);
    let state = p.meteora.as_mut().unwrap();
    let pair = hex::decode(&state.pair_data).unwrap();
    let active = i32_at(&pair, 76);
    let active_array = i64::from(active.div_euclid(70));
    let active_slot = active.rem_euclid(70) as usize;
    let mut sums = [0u64; 2];
    for array in &mut state.bin_arrays {
        let mut raw = hex::decode(&array.data).unwrap();
        for j in 0..70 {
            let o = 56 + j * BIN_SIZE;
            if array.index != active_array || j != active_slot {
                put64(&mut raw, o, 0);
                put64(&mut raw, o + 8, 0);
            }
            sums[0] = sums[0].saturating_add(u64_at(&raw, o));
            sums[1] = sums[1].saturating_add(u64_at(&raw, o + 8));
        }
        array.data = hex::encode(raw);
    }
    let d = hex::decode(&state.pair_data).unwrap();
    state.raw_vault0 = sums[0].saturating_add(u64_at(&d, 216));
    state.raw_vault1 = sums[1].saturating_add(u64_at(&d, 224));
    let raw0 = state.raw_vault0;
    let raw1 = state.raw_vault1;
    p.reserve0 = Amount(raw0.into());
    p.reserve1 = Amount(raw1.into());
    p
}

#[derive(Clone, Copy, Debug, Default)]
struct Trace {
    bins: usize,
    arrays: usize,
    traded_bins: usize,
    rounding_nonzero: usize,
    exhausted: bool,
}
#[derive(Clone, Debug)]
struct RefSwap {
    input: u64,
    output: u64,
    next: Pool,
    trace: Trace,
}

fn initialized(
    s: &xone_domain::meteora::MeteoraState,
    pair: &[u8],
    active: i32,
    zero: bool,
) -> Result<i32, String> {
    let min = i32_at(pair, 24);
    let max = i32_at(pair, 28);
    if !(min..=max).contains(&active) {
        return Err("METEORA_LIQUIDITY_EXHAUSTED".into());
    }
    let bitmap_range = if s.bitmap_extension.is_some() {
        -6656..=6655
    } else {
        -512..=511
    };
    let mut index = i64::from(active.div_euclid(70));
    if !bitmap_range.contains(&index) {
        return Err("METEORA_BITMAP_EXTENSION_REQUIRED".into());
    }
    if s.array_initialized(pair, index).map_err(|e| e.0)? {
        return Ok(active);
    }
    let lo = (*bitmap_range.start()).max(i64::from(min.div_euclid(70)));
    let hi = (*bitmap_range.end()).min(i64::from(max.div_euclid(70)));
    index += if zero { -1 } else { 1 };
    while (lo..=hi).contains(&index) {
        if s.array_initialized(pair, index).map_err(|e| e.0)? {
            let b = index * 70 + if zero { 69 } else { 0 };
            if (min..=max).contains(&(b as i32)) {
                return Ok(b as i32);
            }
            break;
        }
        index += if zero { -1 } else { 1 };
    }
    Err("METEORA_LIQUIDITY_EXHAUSTED".into())
}
fn update_oracle(raw: &mut [u8], timestamp: u64, active: i32) -> Result<(), String> {
    let index = u64_at(raw, 8) as usize;
    let len = u64_at(raw, 24) as usize;
    if len == 0 || index >= len {
        return Err("METEORA_ARITHMETIC".into());
    }
    let offset = 32 + index * 32;
    let elapsed = (timestamp as i64)
        .checked_sub(i64_at(raw, offset + 24))
        .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?;
    let cumulative = i128::from_le_bytes(raw[offset..offset + 16].try_into().unwrap())
        .checked_add(i128::from(active) * i128::from(elapsed))
        .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?;
    let dst = if timestamp
        .checked_sub(u64_at(raw, offset + 16))
        .ok_or_else(|| "METEORA_ARITHMETIC".to_string())?
        >= 120
    {
        let next = (index + 1) % len;
        put64(raw, 8, next as u64);
        put64(raw, 16, u64_at(raw, 16).max((next + 1) as u64));
        put64(raw, 32 + next * 32 + 16, timestamp);
        32 + next * 32
    } else {
        offset
    };
    raw[dst..dst + 16].copy_from_slice(&cumulative.to_le_bytes());
    put64(raw, dst + 24, timestamp);
    Ok(())
}
fn has_liquidity_after(
    s: &xone_domain::meteora::MeteoraState,
    pair: &[u8],
    arrays: &[Vec<u8>],
    active: i32,
    zero: bool,
) -> bool {
    let min = i32_at(pair, 24);
    let max = i32_at(pair, 28);
    let mut b = active;
    let current_index = i64::from(b.div_euclid(70));
    if let Some(ai) = s.bin_arrays.iter().position(|a| a.index == current_index) {
        let o = 56 + b.rem_euclid(70) as usize * BIN_SIZE;
        let side = if zero { 8 } else { 0 };
        if u64_at(&arrays[ai], o + side) > 0 {
            return true;
        }
    }
    for _ in 0..(s.max_steps + 2) {
        b = if zero {
            b.saturating_sub(1)
        } else {
            b.saturating_add(1)
        };
        if !(min..=max).contains(&b) {
            return false;
        }
        let idx = i64::from(b.div_euclid(70));
        let Some(ai) = s.bin_arrays.iter().position(|a| a.index == idx) else {
            continue;
        };
        let o = 56 + b.rem_euclid(70) as usize * BIN_SIZE;
        let side = if zero { 8 } else { 0 };
        if u64_at(&arrays[ai], o + side) > 0 {
            return true;
        }
    }
    false
}

fn reference_raw(
    pool: &Pool,
    specified: u64,
    zero: bool,
    exact_out: bool,
) -> Result<RefSwap, String> {
    let s = pool.meteora.as_ref().ok_or("METEORA_STATE_REQUIRED")?;
    if specified == 0 {
        return Err(if exact_out {
            "METEORA_U64_TARGET"
        } else {
            "METEORA_U64_INPUT"
        }
        .into());
    }
    let mut d = hex::decode(&s.pair_data).map_err(|_| "METEORA_ACCOUNT_ENCODING")?;
    let mut oracle = hex::decode(&s.oracle_data).map_err(|_| "METEORA_ACCOUNT_ENCODING")?;
    let mut arrays: Vec<Vec<u8>> = s
        .bin_arrays
        .iter()
        .map(|a| hex::decode(&a.data).map_err(|_| "METEORA_ACCOUNT_ENCODING".to_string()))
        .collect::<Result<_, _>>()?;
    let fee_on_input = d[36] == 0 || !zero;
    let start = i32_at(&d, 76);
    let mut active = start;
    let mut left = specified;
    let mut output = 0u64;
    let mut consumed = 0u64;
    let mut trace = Trace::default();
    let elapsed = s
        .timestamp
        .checked_sub(u64_at(&d, 56))
        .ok_or("METEORA_ARITHMETIC")?;
    if elapsed >= u64::from(u16_at(&d, 10)) {
        put32(&mut d, 48, active as u32);
        let reference = if elapsed < u64::from(u16_at(&d, 12)) {
            u32_at(&d, 40)
                .checked_mul(u32::from(u16_at(&d, 14)))
                .ok_or("METEORA_ARITHMETIC")?
                / 10_000
        } else {
            0
        };
        put32(&mut d, 44, reference);
    }
    while left > 0 {
        if trace.bins >= s.max_steps as usize {
            return Err("METEORA_STEP_BUDGET".into());
        }
        let before_array = active.div_euclid(70);
        active = initialized(s, &d, active, zero)?;
        let index = i64::from(active.div_euclid(70));
        let i = s
            .bin_arrays
            .iter()
            .position(|a| a.index == index)
            .ok_or("METEORA_ARRAY_COVERAGE")?;
        if index != i64::from(start.div_euclid(70)) {
            trace.arrays += 1;
        }
        if index != i64::from(before_array) {
            trace.arrays += 1;
        }
        trace.bins += 1;
        let o = 56 + active.rem_euclid(70) as usize * BIN_SIZE;
        let side = if zero { 8 } else { 0 };
        let max_out = u64_at(&arrays[i], o + side);
        if max_out > 0 {
            trace.traded_bins += 1;
            let distance = i64::from(i32_at(&d, 48)).abs_diff(i64::from(active));
            let volatility =
                (u64::from(u32_at(&d, 44)) + distance * 10_000).min(u64::from(u32_at(&d, 20)));
            put32(&mut d, 40, volatility as u32);
            let price = u128_at(&arrays[i], o + 16);
            let rate = fee_rate(&d)?;
            let (used, bin_out, delivered, fee) = if !fee_on_input {
                let capacity = amount_in(max_out, price, zero)?;
                if exact_out {
                    let output_fee = u64::try_from(ceil(u128::from(max_out) * rate, F)?)
                        .map_err(|_| "METEORA_ARITHMETIC")?;
                    let room = max_out
                        .checked_sub(output_fee)
                        .ok_or("METEORA_ARITHMETIC")?;
                    let target = if left < room { left } else { room };
                    let gross = u64::try_from(
                        u128::from(target)
                            .checked_add(ceil(u128::from(target) * rate, F - rate)?)
                            .ok_or("METEORA_ARITHMETIC")?,
                    )
                    .map_err(|_| "METEORA_ARITHMETIC")?;
                    // swap_exact_out2 derives gross output first and then
                    // rounds the required input independently.  Its bin usage
                    // may be smaller than the exact-in capacity, so do not
                    // clamp this value to the forward quote's capacity.
                    let used = amount_in(gross, price, zero)?;
                    let physical_raw = amount_out(used, price, zero)?;
                    let physical = if physical_raw > max_out {
                        max_out
                    } else {
                        physical_raw
                    };
                    let fee = u64::try_from(ceil(u128::from(physical) * rate, F)?)
                        .map_err(|_| "METEORA_ARITHMETIC")?;
                    if physical.checked_sub(fee).ok_or("METEORA_ARITHMETIC")? < target {
                        return Err("METEORA_EXACT_OUT_UNDERDELIVERY".into());
                    }
                    (used, physical, target, fee)
                } else {
                    let used = if left < capacity { left } else { capacity };
                    let physical_raw = amount_out(used, price, zero)?;
                    let physical = if physical_raw > max_out {
                        max_out
                    } else {
                        physical_raw
                    };
                    let fee = u64::try_from(ceil(u128::from(physical) * rate, F)?)
                        .map_err(|_| "METEORA_ARITHMETIC")?;
                    (
                        used,
                        physical,
                        physical.checked_sub(fee).ok_or("METEORA_ARITHMETIC")?,
                        fee,
                    )
                }
            } else if exact_out {
                let target = if left < max_out { left } else { max_out };
                let net = amount_in(target, price, zero)?;
                let fee = u64::try_from(ceil(u128::from(net) * rate, F - rate)?)
                    .map_err(|_| "METEORA_ARITHMETIC")?;
                let used = net.checked_add(fee).ok_or("METEORA_ARITHMETIC")?;
                let physical_raw = amount_out(net, price, zero)?;
                let physical = if physical_raw > max_out {
                    max_out
                } else {
                    physical_raw
                };
                if physical < target {
                    return Err("METEORA_EXACT_OUT_UNDERDELIVERY".into());
                }
                (used, physical, target, fee)
            } else {
                let capacity = amount_in(max_out, price, zero)?;
                let max_fee = u64::try_from(ceil(u128::from(capacity) * rate, F - rate)?)
                    .map_err(|_| "METEORA_ARITHMETIC")?;
                let cap = capacity.checked_add(max_fee).ok_or("METEORA_ARITHMETIC")?;
                if left > cap {
                    (cap, max_out, max_out, max_fee)
                } else {
                    let fee = u64::try_from(ceil(u128::from(left) * rate, F)?)
                        .map_err(|_| "METEORA_ARITHMETIC")?;
                    let net = left.checked_sub(fee).ok_or("METEORA_ARITHMETIC")?;
                    let physical_raw = amount_out(net, price, zero)?;
                    let physical = if physical_raw > max_out {
                        max_out
                    } else {
                        physical_raw
                    };
                    (left, physical, physical, fee)
                }
            };
            let protocol = u64::try_from(u128::from(fee) * u128::from(u16_at(&d, 32)) / 10_000)
                .map_err(|_| "METEORA_ARITHMETIC")?;
            let supply = u128_at(&arrays[i], o + 32) >> 64;
            if supply == 0 {
                return Err("METEORA_BIN_SUPPLY".into());
            }
            let growth = ((BigUint::from(fee - protocol) << 64usize) / BigUint::from(supply))
                .to_u128()
                .ok_or("METEORA_ARITHMETIC")?;
            let fee_offset = o + if fee_on_input && zero { 80 } else { 96 };
            let next_growth = u128_at(&arrays[i], fee_offset)
                .checked_add(growth)
                .ok_or("METEORA_ARITHMETIC")?;
            put128(&mut arrays[i], fee_offset, next_growth);
            let input_offset = o + if zero { 0 } else { 8 };
            let output_offset = o + if zero { 8 } else { 0 };
            let add = used
                .checked_sub(if fee_on_input { fee } else { 0 })
                .ok_or("METEORA_ARITHMETIC")?;
            let next_input = u64_at(&arrays[i], input_offset)
                .checked_add(add)
                .ok_or("METEORA_ARITHMETIC")?;
            let next_output = u64_at(&arrays[i], output_offset)
                .checked_sub(bin_out)
                .ok_or("METEORA_ARITHMETIC")?;
            put64(&mut arrays[i], input_offset, next_input);
            put64(&mut arrays[i], output_offset, next_output);
            let rounding = if exact_out && !fee_on_input {
                bin_out
                    .checked_sub(fee)
                    .and_then(|v| v.checked_sub(delivered))
                    .ok_or("METEORA_ARITHMETIC")?
            } else {
                0
            };
            if rounding > 0 {
                trace.rounding_nonzero += 1;
            }
            let pf = 216 + if fee_on_input && zero { 0 } else { 8 };
            let next_protocol_fee = u64_at(&d, pf)
                .checked_add(protocol)
                .and_then(|v| v.checked_add(rounding))
                .ok_or("METEORA_ARITHMETIC")?;
            put64(&mut d, pf, next_protocol_fee);
            left = left
                .checked_sub(if exact_out { delivered } else { used })
                .ok_or("METEORA_ARITHMETIC")?;
            consumed = consumed.checked_add(used).ok_or("METEORA_ARITHMETIC")?;
            output = output.checked_add(delivered).ok_or("METEORA_ARITHMETIC")?;
        }
        if left > 0 {
            active = if zero {
                active.checked_sub(1)
            } else {
                active.checked_add(1)
            }
            .ok_or("METEORA_ARITHMETIC")?;
        }
    }
    if output == 0 {
        return Err("METEORA_INSUFFICIENT_OUTPUT".into());
    }
    trace.exhausted = !has_liquidity_after(s, &d, &arrays, active, zero);
    put32(&mut d, 76, active as u32);
    if active != start {
        put64(&mut d, 56, s.timestamp);
    }
    update_oracle(&mut oracle, s.timestamp, start)?;
    let mut next = pool.clone();
    let n = next.meteora.as_mut().unwrap();
    n.derived = true;
    n.pair_data = hex::encode(d);
    n.oracle_data = hex::encode(oracle);
    for (a, raw) in n.bin_arrays.iter_mut().zip(arrays) {
        a.data = hex::encode(raw);
    }
    if zero {
        n.raw_vault0 = n
            .raw_vault0
            .checked_add(consumed)
            .ok_or("METEORA_ARITHMETIC")?;
        n.raw_vault1 = n
            .raw_vault1
            .checked_sub(output)
            .ok_or("METEORA_ARITHMETIC")?;
    } else {
        n.raw_vault1 = n
            .raw_vault1
            .checked_add(consumed)
            .ok_or("METEORA_ARITHMETIC")?;
        n.raw_vault0 = n
            .raw_vault0
            .checked_sub(output)
            .ok_or("METEORA_ARITHMETIC")?;
    }
    let raw0 = n.raw_vault0;
    let raw1 = n.raw_vault1;
    next.reserve0 = Amount(raw0.into());
    next.reserve1 = Amount(raw1.into());
    Ok(RefSwap {
        input: consumed,
        output,
        next,
        trace,
    })
}

fn reference(pool: &Pool, specified: u64, zero: bool, exact_out: bool) -> Result<RefSwap, String> {
    pool.validate().map_err(|e| e.0)?;
    let result = reference_raw(pool, specified, zero, exact_out)?;
    result.next.validate().map_err(|e| e.0)?;
    Ok(result)
}

fn assert_post(actual: &Pool, expected: &Pool) {
    let a = actual.meteora.as_ref().unwrap();
    let b = expected.meteora.as_ref().unwrap();
    let ad = hex::decode(&a.pair_data).unwrap();
    let bd = hex::decode(&b.pair_data).unwrap();
    assert_eq!(i32_at(&ad, 76), i32_at(&bd, 76), "active bin");
    assert_eq!(u32_at(&ad, 40), u32_at(&bd, 40), "volatility");
    assert_eq!(u32_at(&ad, 44), u32_at(&bd, 44), "reference volatility");
    assert_eq!(u32_at(&ad, 48), u32_at(&bd, 48), "reference bin");
    assert_eq!(u64_at(&ad, 216), u64_at(&bd, 216), "protocol fee token0");
    assert_eq!(u64_at(&ad, 224), u64_at(&bd, 224), "protocol fee token1");
    assert_eq!(a.raw_vault0, b.raw_vault0);
    assert_eq!(a.raw_vault1, b.raw_vault1);
    assert_eq!(a.oracle_data, b.oracle_data);
    for (aa, bb) in a.bin_arrays.iter().zip(&b.bin_arrays) {
        let ar = hex::decode(&aa.data).unwrap();
        let br = hex::decode(&bb.data).unwrap();
        assert_eq!(aa.index, bb.index);
        for j in 0..70 {
            let o = 56 + j * BIN_SIZE;
            assert_eq!(
                u64_at(&ar, o),
                u64_at(&br, o),
                "bin {} X",
                aa.index * 70 + j as i64
            );
            assert_eq!(
                u64_at(&ar, o + 8),
                u64_at(&br, o + 8),
                "bin {} Y",
                aa.index * 70 + j as i64
            );
            assert_eq!(u128_at(&ar, o + 80), u128_at(&br, o + 80));
            assert_eq!(u128_at(&ar, o + 96), u128_at(&br, o + 96));
        }
    }
    assert_eq!(actual, expected);
}
fn error_code(e: &xone_domain::Error) -> String {
    e.0.clone()
}

fn max_output_capacity(pool: &Pool, zero: bool) -> Option<u64> {
    let s = pool.meteora.as_ref()?;
    let mut d = hex::decode(&s.pair_data).ok()?;
    let raws: Vec<Vec<u8>> = s
        .bin_arrays
        .iter()
        .map(|a| hex::decode(&a.data).ok())
        .collect::<Option<_>>()?;
    let min_array = s.bin_arrays.iter().map(|a| a.index).min()?;
    let max_array = s.bin_arrays.iter().map(|a| a.index).max()?;
    let mut active = i32_at(&d, 76);
    let elapsed = s.timestamp.checked_sub(u64_at(&d, 56))?;
    if elapsed >= u64::from(u16_at(&d, 10)) {
        put32(&mut d, 48, active as u32);
        let reference = if elapsed < u64::from(u16_at(&d, 12)) {
            u32_at(&d, 40).checked_mul(u32::from(u16_at(&d, 14)))? / 10_000
        } else {
            0
        };
        put32(&mut d, 44, reference);
    }
    let fee_on_input = d[36] == 0 || !zero;
    let mut total = 0u64;
    for _ in 0..s.max_steps {
        if !(i32_at(&d, 24)..=i32_at(&d, 28)).contains(&active) {
            break;
        }
        // Match the program's initialized-array search.  A missing array is
        // crossed in one traversal step by production, while scanning every
        // empty bin here would undercount capacity before max_steps.
        let Some(next_active) = initialized(s, &d, active, zero).ok() else {
            break;
        };
        active = next_active;
        let index = i64::from(active.div_euclid(70));
        if index < min_array || index > max_array {
            break;
        }
        let Some(i) = s.bin_arrays.iter().position(|a| a.index == index) else {
            active = if zero { active - 1 } else { active + 1 };
            continue;
        };
        let raw = &raws[i];
        let o = 56 + active.rem_euclid(70) as usize * BIN_SIZE;
        let max_out = u64_at(raw, o + if zero { 8 } else { 0 });
        if max_out > 0 {
            let distance = i64::from(i32_at(&d, 48)).abs_diff(i64::from(active));
            let vol = (u64::from(u32_at(&d, 44)) + distance * 10_000).min(u64::from(u32_at(&d, 20)))
                as u32;
            put32(&mut d, 40, vol);
            let rate = fee_rate(&d).ok()?;
            let delivered = if fee_on_input {
                max_out
            } else {
                max_out
                    .saturating_sub(u64::try_from(ceil(u128::from(max_out) * rate, F).ok()?).ok()?)
            };
            if delivered == 0 {
                active = if zero {
                    active.checked_sub(1)?
                } else {
                    active.checked_add(1)?
                };
                continue;
            }
            total = total.checked_add(delivered)?;
        }
        active = if zero {
            active.checked_sub(1)?
        } else {
            active.checked_add(1)?
        };
        if !(i32_at(&d, 24)..=i32_at(&d, 28)).contains(&active) {
            break;
        }
    }
    Some(total)
}

fn max_reachable_output(pool: &Pool, zero: bool) -> Option<u64> {
    let capacity = max_output_capacity(pool, zero)?;
    (capacity > 0).then_some(capacity)
}

fn first_bin_capacity(pool: &Pool, zero: bool) -> Option<u64> {
    let s = pool.meteora.as_ref()?;
    let d = hex::decode(&s.pair_data).ok()?;
    let active = i32_at(&d, 76);
    let index = i64::from(active.div_euclid(70));
    let i = s.bin_arrays.iter().position(|a| a.index == index)?;
    let raw = hex::decode(&s.bin_arrays[i].data).ok()?;
    let o = 56 + active.rem_euclid(70) as usize * BIN_SIZE;
    let max_out = u64_at(&raw, o + if zero { 8 } else { 0 });
    if max_out == 0 {
        return None;
    }
    let price = u128_at(&raw, o + 16);
    let capacity = amount_in(max_out, price, zero).ok()?;
    let fee_on_input = d[36] == 0 || !zero;
    if !fee_on_input {
        return Some(capacity);
    }
    let rate = fee_rate(&d).ok()?;
    let mut lo = capacity;
    let mut hi = capacity.checked_add(
        u64::try_from(ceil(u128::from(capacity) * rate, F - rate).ok()?)
            .ok()?
            .saturating_add(2),
    )?;
    while amount_out(
        hi.checked_sub(u64::try_from(ceil(u128::from(hi) * rate, F).ok()?).ok()?)?,
        price,
        zero,
    )
    .ok()?
        < max_out
    {
        hi = hi.checked_add(1)?;
    }
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let fee = u64::try_from(ceil(u128::from(mid) * rate, F).ok()?).ok()?;
        if amount_out(mid.checked_sub(fee)?, price, zero).ok()? >= max_out {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    Some(lo)
}

fn record_error(map: &mut std::collections::BTreeMap<String, usize>, code: &str) {
    *map.entry(code.to_owned()).or_default() += 1;
}

fn fixture_sets() -> (Vec<Pool>, Vec<Pool>) {
    let all = fixtures();
    let input = all
        .iter()
        .filter(|p| p.protocol == xone_domain::meteora::PROFILE)
        .cloned()
        .collect();
    let output = all
        .iter()
        .filter(|p| p.protocol == xone_domain::meteora::ONLY_Y_PROFILE)
        .cloned()
        .collect();
    (input, output)
}

#[test]
fn meteora_random_exact_in_differential() {
    let (input_owned, output_owned) = fixture_sets();
    let input_fixtures: Vec<&Pool> = input_owned.iter().collect();
    let output_fixtures: Vec<&Pool> = output_owned.iter().collect();
    let mut rng = Rng::new(0x6a09e667f3bcc909);
    let mut exact_in = [0usize; 2];
    let mut crossed = [0usize; 2];
    let mut boundary = [0usize; 2];
    let mut ordinary = [0usize; 2];
    let mut error_counts = std::collections::BTreeMap::new();

    let mut attempts = 0usize;
    while exact_in.iter().any(|n| *n < 200) {
        attempts += 1;
        assert!(attempts < 500);
        let zero = attempts & 1 == 0;
        let base = if attempts.is_multiple_of(3) {
            output_fixtures[(rng.next() as usize) % output_fixtures.len()]
        } else {
            input_fixtures[(rng.next() as usize) % input_fixtures.len()]
        };
        let prefer_boundary = exact_in[zero as usize] % 2 == 0;
        let p = random_pool(base, &mut rng, zero, prefer_boundary);
        let amount = rng.range(1, 8_000_000_000);
        let expected = reference_raw(&p, amount, zero, false);
        let actual = meteora::quote_exact_in(&p, &Amount(amount.into()), zero);
        match (expected, actual) {
            (Ok(r), Ok(q)) => {
                assert_eq!(q.amount_out, Amount(r.output.into()));
                assert_eq!(q.consumed_in, Amount(r.input.into()));
                assert_post(&q.next_pool, &r.next);
                exact_in[zero as usize] += 1;
                if r.trace.traded_bins >= 2 {
                    crossed[zero as usize] += 1;
                }
                if prefer_boundary {
                    boundary[zero as usize] += 1;
                } else {
                    ordinary[zero as usize] += 1;
                }
            }
            (Err(e), Err(a)) => {
                record_error(&mut error_counts, &e);
                assert_eq!(e, error_code(&a));
            }
            (Err(e), Ok(_)) => panic!("reference rejected {e}, production accepted"),
            (Ok(_), Err(e)) => panic!("reference accepted, production rejected {e}"),
        }
    }

    assert!(exact_in[0] >= 200 && exact_in[1] >= 200);
    assert!(crossed[0] >= 50 && crossed[1] >= 50);
    assert!(boundary[0] >= 100 && boundary[1] >= 100);
    assert!(ordinary[0] >= 100 && ordinary[1] >= 100);
    eprintln!("meteora exact-in exact_in={exact_in:?} crossed={crossed:?} boundary={boundary:?} ordinary={ordinary:?} errors={error_counts:?}");
}

#[test]
fn meteora_random_exact_out_differential() {
    let (input_owned, output_owned) = fixture_sets();
    let input_fixtures: Vec<&Pool> = input_owned.iter().collect();
    let output_fixtures: Vec<&Pool> = output_owned.iter().collect();
    let mut rng = Rng::new(0xbb67ae8584caa73b);
    let mut exact_out = [0usize; 3];
    let mut crossed_exact_out = [0usize; 3];
    let mut rounding_samples = 0usize;
    let mut error_counts = std::collections::BTreeMap::new();
    let classes = [
        (input_fixtures.as_slice(), true),
        (input_fixtures.as_slice(), false),
        (output_fixtures.as_slice(), true),
    ];
    for (class, (fixtures_for_class, zero)) in classes.iter().enumerate() {
        let mut valid = 0usize;
        let mut tries = 0usize;
        while valid < 200 {
            tries += 1;
            assert!(tries < 3000);
            let base = fixtures_for_class[(rng.next() as usize) % fixtures_for_class.len()];
            let p = random_pool(base, &mut rng, *zero, class < 2);
            let Some(capacity) = max_output_capacity(&p, *zero) else {
                continue;
            };
            let target = rng.range(1, capacity.saturating_div(2).max(1).saturating_add(1));
            let expected = reference_raw(&p, target, *zero, true);
            let actual = meteora::quote_exact_out(&p, &Amount(target.into()), *zero);
            match (expected, actual) {
                (Ok(r), Ok(q)) => {
                    assert_eq!(q.amount_in, Amount(r.input.into()));
                    assert_eq!(q.amount_out, Amount(r.output.into()));
                    assert_post(&q.next_pool, &r.next);
                    // The input-side ExactOut reference must be the minimal
                    // input under the independent ExactIn reference.  The
                    // Only-Y output-side instruction has different per-bin
                    // settlement and is intentionally excluded here.
                    if class < 2 {
                        let forward =
                            reference_raw(&p, r.input, *zero, false).unwrap_or_else(|e| {
                                panic!("ExactOut input had no ExactIn reference: {e}")
                            });
                        assert!(forward.output >= target);
                        if r.input > 0 {
                            let previous = reference_raw(&p, r.input - 1, *zero, false)
                                .unwrap_or_else(|e| {
                                    panic!("ExactOut predecessor had no ExactIn reference: {e}")
                                });
                            assert!(previous.output < target);
                        }
                    }
                    valid += 1;
                    exact_out[class] += 1;
                    if r.trace.traded_bins >= 2 {
                        crossed_exact_out[class] += 1;
                    }
                    if r.trace.rounding_nonzero > 0 {
                        rounding_samples += 1;
                    }
                }
                (Err(e), Err(a)) => {
                    if tries == 1 {
                        eprintln!("first exact-out error class={class} zero={zero} target={target} capacity={capacity} ref={e} prod={}", error_code(&a));
                    }
                    record_error(&mut error_counts, &e);
                    assert_eq!(e, error_code(&a));
                }
                (Err(e), Ok(_)) => {
                    panic!("exact-out reference rejected {e}, production accepted class={class}")
                }
                (Ok(_), Err(e)) => {
                    panic!("exact-out reference accepted, production rejected class={class}: {e}")
                }
            }
        }
    }

    assert!(exact_out.iter().all(|n| *n >= 200));
    assert!(crossed_exact_out.iter().all(|n| *n >= 50));
    assert!(rounding_samples >= 20);
    eprintln!("meteora exact-out exact_out={exact_out:?} crossed={crossed_exact_out:?} rounding={rounding_samples} errors={error_counts:?}");
}

#[test]
fn meteora_random_maximum_differential() {
    let (input_owned, output_owned) = fixture_sets();
    let input_fixtures: Vec<&Pool> = input_owned.iter().collect();
    let output_fixtures: Vec<&Pool> = output_owned.iter().collect();
    let mut rng = Rng::new(0x243f6a8885a308d3);
    let mut max_minus = [0usize; 3];
    let mut max_equal = [0usize; 3];
    let mut max_plus = [0usize; 3];
    let classes = [
        (input_fixtures.as_slice(), true),
        (input_fixtures.as_slice(), false),
        (output_fixtures.as_slice(), true),
    ];
    let mut error_counts = std::collections::BTreeMap::new();
    for (class, (fixtures_for_class, zero)) in classes.iter().enumerate() {
        let mut max_cases = 0usize;
        let mut max_tries = 0usize;
        while max_cases < 20 {
            max_tries += 1;
            assert!(max_tries < 200, "unable to construct maximum class={class}");
            let base = fixtures_for_class[(rng.next() as usize) % fixtures_for_class.len()];
            let p = random_pool(base, &mut rng, *zero, true);
            let max = max_reachable_output(&p, *zero)
                .unwrap_or_else(|| panic!("reference found no maximum class={class}"));
            for target in [max.saturating_sub(1), max, max.saturating_add(1)] {
                let expected = reference_raw(&p, target, *zero, true);
                let actual = meteora::quote_exact_out(&p, &Amount(target.into()), *zero);
                match (expected, actual) {
                    (Ok(r), Ok(q)) => {
                        assert_eq!(q.amount_in, Amount(r.input.into()));
                        assert_eq!(q.amount_out, Amount(r.output.into()));
                        assert_post(&q.next_pool, &r.next);
                        if target == max.saturating_sub(1) {
                            max_minus[class] += 1;
                        }
                        if target == max {
                            max_equal[class] += 1;
                        }
                        if target == max.saturating_add(1) {
                            panic!(
                                "reference maximum+1 unexpectedly accepted class={class} max={max}"
                            );
                        }
                    }
                    (Err(e), Err(a)) => {
                        record_error(&mut error_counts, &e);
                        assert_eq!(e, error_code(&a));
                        if target == max.saturating_add(1) {
                            max_plus[class] += 1;
                        }
                    }
                    (Err(e), Ok(_)) => {
                        panic!("maximum target reference rejected {e}, production accepted")
                    }
                    (Ok(_), Err(e)) => {
                        panic!("maximum target reference accepted, production rejected {e}")
                    }
                }
            }
            max_cases += 1;
        }
    }
    assert!(max_minus.iter().all(|n| *n >= 20));
    assert!(max_equal.iter().all(|n| *n >= 20));
    assert!(max_plus.iter().all(|n| *n >= 20));
    eprintln!("meteora maximum minus={max_minus:?} equal={max_equal:?} plus={max_plus:?}");
}

#[test]
fn meteora_random_single_bin_differential() {
    let (input_owned, _) = fixture_sets();
    let input_fixtures: Vec<&Pool> = input_owned.iter().collect();
    let mut rng = Rng::new(0x3c6ef372fe94f82b);
    let mut exhaustion = [0usize; 2];
    let mut error_counts = std::collections::BTreeMap::new();
    for zero in [true, false] {
        let mut made = 0usize;
        let mut tries = 0usize;
        while made < 20 {
            tries += 1;
            assert!(tries < 200);
            let p = single_bin_pool(
                input_fixtures[(rng.next() as usize) % input_fixtures.len()],
                &mut rng,
                zero,
            );
            let Some(cap) = first_bin_capacity(&p, zero) else {
                continue;
            };
            for amount in [cap.saturating_sub(1), cap, cap.saturating_add(1)] {
                let expected = reference_raw(&p, amount, zero, false);
                let actual = meteora::quote_exact_in(&p, &Amount(amount.into()), zero);
                match (expected, actual) {
                    (Ok(r), Ok(q)) => {
                        assert_eq!(q.amount_out, Amount(r.output.into()));
                        assert_post(&q.next_pool, &r.next);
                    }
                    (Err(e), Err(a)) => {
                        record_error(&mut error_counts, &e);
                        assert_eq!(e, error_code(&a));
                    }
                    (Err(e), Ok(_)) => {
                        panic!("single-bin reference rejected {e}, production accepted")
                    }
                    (Ok(_), Err(e)) => {
                        panic!("single-bin reference accepted, production rejected {e}")
                    }
                }
            }
            made += 1;
            exhaustion[zero as usize] += 1;
        }
    }
    assert!(exhaustion[0] >= 20 && exhaustion[1] >= 20);
    eprintln!("meteora single-bin exhaustion={exhaustion:?} errors={error_counts:?}");
}

#[test]
fn meteora_random_continuous_differential() {
    let (input_owned, output_owned) = fixture_sets();
    let input: Vec<&Pool> = input_owned.iter().collect();
    let output: Vec<&Pool> = output_owned.iter().collect();
    let mut rng = Rng::new(0x510e527fade682d1);
    let mut counts = [[0usize; 2]; 2];
    let mut profile_counts = [[[0usize; 2]; 2]; 2];
    let mut crossed = [0usize; 2];
    for initial_zero in [true, false] {
        let mut done = 0;
        while done < 100 {
            let only_y = done < 50;
            let base = if only_y {
                output[(rng.next() as usize) % output.len()]
            } else {
                input[(rng.next() as usize) % input.len()]
            };
            let first_amount = rng.range(1, 8_000_000_000);
            let pool = random_pool(base, &mut rng, initial_zero, false);
            let first = match (
                reference_raw(&pool, first_amount, initial_zero, false),
                meteora::quote_exact_in(&pool, &Amount(first_amount.into()), initial_zero),
            ) {
                (Ok(r), Ok(q)) => {
                    assert_post(&q.next_pool, &r.next);
                    if r.trace.traded_bins >= 2 {
                        crossed[initial_zero as usize] += 1;
                    }
                    q
                }
                (Err(e), Err(a)) => {
                    assert_eq!(e, error_code(&a));
                    continue;
                }
                (Err(e), Ok(_)) => panic!("first reference rejected {e}"),
                (Ok(_), Err(e)) => panic!("first production rejected {e}"),
            };
            let second_zero = if done % 2 == 0 {
                initial_zero
            } else {
                !initial_zero
            };
            let second_is_out = done < 50;
            if second_is_out {
                let cap = max_output_capacity(&first.next_pool, second_zero)
                    .expect("continuous output capacity");
                let target = rng.range(1, cap.saturating_div(2).max(1).saturating_add(1));
                match (
                    reference_raw(&first.next_pool, target, second_zero, true),
                    meteora::quote_exact_out(&first.next_pool, &Amount(target.into()), second_zero),
                ) {
                    (Ok(r), Ok(q)) => {
                        assert_eq!(q.amount_out, Amount(r.output.into()));
                        assert_post(&q.next_pool, &r.next);
                        counts[initial_zero as usize][second_zero as usize] += 1;
                        profile_counts[only_y as usize][initial_zero as usize]
                            [second_zero as usize] += 1;
                    }
                    (Err(e), Err(a)) => {
                        assert_eq!(e, error_code(&a));
                        continue;
                    }
                    (Err(e), Ok(_)) => panic!("second exact-out reference rejected {e}"),
                    (Ok(_), Err(e)) => panic!("second exact-out production rejected {e}"),
                }
            } else {
                let amount = rng.range(1, 8_000_000_000);
                match (
                    reference_raw(&first.next_pool, amount, second_zero, false),
                    meteora::quote_exact_in(&first.next_pool, &Amount(amount.into()), second_zero),
                ) {
                    (Ok(r), Ok(q)) => {
                        assert_post(&q.next_pool, &r.next);
                        counts[initial_zero as usize][second_zero as usize] += 1;
                        profile_counts[only_y as usize][initial_zero as usize]
                            [second_zero as usize] += 1;
                    }
                    (Err(e), Err(a)) => {
                        assert_eq!(e, error_code(&a));
                        continue;
                    }
                    (Err(e), Ok(_)) => panic!("second exact-in reference rejected {e}"),
                    (Ok(_), Err(e)) => panic!("second exact-in production rejected {e}"),
                }
            }
            done += 1;
        }
    }
    assert!(counts.iter().flatten().all(|n| *n >= 25));
    assert!(profile_counts.iter().flatten().flatten().all(|n| *n >= 25));
    assert!(crossed.iter().all(|n| *n >= 50));
    eprintln!(
        "meteora continuous counts={counts:?} profiles={profile_counts:?} crossed={crossed:?}"
    );
}

#[test]
fn meteora_random_rejection_differential() {
    let (input_owned, output_owned) = fixture_sets();
    let input_fixtures: Vec<&Pool> = input_owned.iter().collect();
    let output_fixtures: Vec<&Pool> = output_owned.iter().collect();
    let mut rng = Rng::new(0xa54ff53a5f1d36f1);
    let mut rejection = [0usize; 6];
    for i in 0..32 {
        // Independently randomized states for each direction/profile
        // combination keep both fee modes represented in every rejection
        // category.
        let (base, zero) = match i % 4 {
            0 => (
                output_fixtures[(rng.next() as usize) % output_fixtures.len()],
                true,
            ),
            1 => (
                input_fixtures[(rng.next() as usize) % input_fixtures.len()],
                false,
            ),
            2 => (
                input_fixtures[(rng.next() as usize) % input_fixtures.len()],
                true,
            ),
            _ => (
                output_fixtures[(rng.next() as usize) % output_fixtures.len()],
                false,
            ),
        };
        let p = random_pool(base, &mut rng, zero, i % 4 == 0);
        let expected = reference(&p, 0, zero, false);
        let actual = meteora::quote_exact_in(&p, &Amount::zero(), zero);
        assert_eq!(expected.err(), actual.err().map(|e| error_code(&e)));
        rejection[0] += 1;
        let mut dust_pool = p.clone();
        {
            let state = dust_pool.meteora.as_mut().unwrap();
            for array in &mut state.bin_arrays {
                let mut raw = hex::decode(&array.data).unwrap();
                for j in 0..70 {
                    let o = 56 + j * BIN_SIZE;
                    put64(&mut raw, o, 0);
                    put64(&mut raw, o + 8, 0);
                }
                array.data = hex::encode(raw);
            }
            let pair = hex::decode(&state.pair_data).unwrap();
            state.raw_vault0 = u64_at(&pair, 216);
            state.raw_vault1 = u64_at(&pair, 224);
        }
        let dust_vault0 = dust_pool.meteora.as_ref().unwrap().raw_vault0;
        let dust_vault1 = dust_pool.meteora.as_ref().unwrap().raw_vault1;
        dust_pool.reserve0 = Amount(dust_vault0.into());
        dust_pool.reserve1 = Amount(dust_vault1.into());
        let dust = reference(&dust_pool, 1, zero, false);
        let dust_actual = meteora::quote_exact_in(&dust_pool, &Amount(1u64.into()), zero);
        match (dust, dust_actual) {
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a));
                rejection[1] += 1;
            }
            (Err(e), Ok(_)) => panic!("dust reference rejected {e}, production accepted"),
            (Ok(_), Err(e)) => panic!("dust reference accepted, production rejected {e}"),
            (Ok(_), Ok(_)) => panic!("dust unexpectedly accepted"),
        }
        let max = max_reachable_output(&p, zero)
            .unwrap_or_else(|| panic!("reference found no rejection maximum"));
        let over = reference(&p, max.saturating_add(1), zero, true);
        let over_actual = meteora::quote_exact_out(&p, &Amount(max.saturating_add(1).into()), zero);
        assert_eq!(over.err(), over_actual.err().map(|e| error_code(&e)));
        rejection[2] += 1;
        let mut limited = p.clone();
        limited.meteora.as_mut().unwrap().max_steps = 1;
        let step_amount = u64::MAX / 4;
        let step = reference(&limited, step_amount, zero, false);
        let step_actual = meteora::quote_exact_in(&limited, &Amount(step_amount.into()), zero);
        match (step, step_actual) {
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a));
                rejection[3] += 1;
            }
            (Err(e), Ok(_)) => panic!("step-budget reference rejected {e}, production accepted"),
            (Ok(_), Err(e)) => panic!("step-budget reference accepted, production rejected {e}"),
            (Ok(_), Ok(_)) => panic!("step-budget unexpectedly accepted"),
        }
        let mut invalid = p.clone();
        let ss = invalid.meteora.as_mut().unwrap();
        let mut d = hex::decode(&ss.pair_data).unwrap();
        put16(&mut d, 80, 0);
        ss.pair_data = hex::encode(d);
        let bad = reference(&invalid, 10_000, zero, false);
        let bad_actual = meteora::quote_exact_in(&invalid, &Amount(10_000u64.into()), zero);
        match (bad, bad_actual) {
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a));
                rejection[4] += 1;
            }
            (Err(e), Ok(_)) => {
                panic!("invalid-parameter reference rejected {e}, production accepted")
            }
            (Ok(_), Err(e)) => {
                panic!("invalid-parameter reference accepted, production rejected {e}")
            }
            (Ok(_), Ok(_)) => panic!("invalid parameter unexpectedly accepted"),
        }
        let mut overflow = p.clone();
        let ss = overflow.meteora.as_mut().unwrap();
        let mut d = hex::decode(&ss.pair_data).unwrap();
        put64(&mut d, 216, u64::MAX - 1);
        ss.raw_vault0 = u64::MAX;
        ss.pair_data = hex::encode(d);
        overflow.reserve0 = Amount(u64::MAX.into());
        let ov = reference(&overflow, 10_000_000, zero, false);
        let ov_actual = meteora::quote_exact_in(&overflow, &Amount(10_000_000u64.into()), zero);
        match (ov, ov_actual) {
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a));
                rejection[5] += 1;
            }
            (Err(e), Ok(_)) => panic!("overflow reference rejected {e}, production accepted"),
            (Ok(_), Err(e)) => panic!("overflow reference accepted, production rejected {e}"),
            (Ok(_), Ok(_)) => panic!("overflow unexpectedly accepted"),
        }
    }

    assert!(rejection.iter().all(|n| *n >= 10));
    eprintln!("meteora rejection={rejection:?}");
}
