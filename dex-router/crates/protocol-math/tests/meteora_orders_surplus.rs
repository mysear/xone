use num_bigint::BigUint;
use num_traits::ToPrimitive;
use serde_json::Value;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{exact_out::quote_exact_out_with_mode, quote_exact_in, quote_exact_out};

const Q: u128 = 1u128 << 64;
const F: u128 = 1_000_000_000;

fn u16_at(raw: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(raw[offset..offset + 2].try_into().unwrap())
}
fn u32_at(raw: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap())
}
fn u64_at(raw: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(raw[offset..offset + 8].try_into().unwrap())
}
fn i32_at(raw: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap())
}
fn ceil_ref(n: u128, d: u128) -> u128 {
    n / d + u128::from(!n.is_multiple_of(d))
}
fn amount_in_ref(output: u64, price: u128, zero: bool) -> Option<u64> {
    let (n, d) = if zero {
        (BigUint::from(output) << 64, BigUint::from(price))
    } else {
        (
            BigUint::from(output) * BigUint::from(price),
            BigUint::from(Q),
        )
    };
    ((n + &d - BigUint::from(1u8)) / d).to_u64()
}
fn amount_out_ref(input: u64, price: u128, zero: bool) -> Option<u64> {
    let (n, d) = if zero {
        (
            BigUint::from(input) * BigUint::from(price),
            BigUint::from(Q),
        )
    } else {
        (BigUint::from(input) << 64, BigUint::from(price))
    };
    (n / d).to_u64()
}
fn fee_rate_ref(pair: &[u8]) -> u128 {
    let base = u128::from(u16_at(pair, 8))
        * u128::from(u16_at(pair, 80))
        * 10
        * 10u128.pow(pair[34].into());
    let v = u128::from(u32_at(pair, 40)) * u128::from(u16_at(pair, 80));
    let variable = ceil_ref(v * v * u128::from(u32_at(pair, 16)), 100_000_000_000);
    (base + variable).min(100_000_000)
}

/// Decoded state for the independent ExactIn model.  The randomized tests call
/// the model thousands of times, so account hex is decoded once per generated
/// pool instead of once per input probe.
struct ReferencePool {
    pair: Vec<u8>,
    arrays: Vec<(i64, Vec<u8>)>,
    timestamp: u64,
    max_steps: usize,
}

fn reference_pool(pool: &Pool) -> Option<ReferencePool> {
    let state = pool.meteora.as_ref()?;
    Some(ReferencePool {
        pair: hex::decode(&state.pair_data).ok()?,
        arrays: state
            .bin_arrays
            .iter()
            .map(|array| hex::decode(&array.data).ok().map(|raw| (array.index, raw)))
            .collect::<Option<Vec<_>>>()?,
        timestamp: state.timestamp,
        max_steps: state.max_steps as usize,
    })
}

/// Independent ExactIn output model for the three order layers. It only reads
/// retained account bytes and does not call protocol-math.
fn reference_exact_in_output(
    reference: &ReferencePool,
    input: u64,
    zero: bool,
) -> Option<(u64, bool)> {
    let mut pair = reference.pair.clone();
    let mut active = i32_at(&pair, 76);
    let direction = if zero { -1 } else { 1 };
    let mut left = input;
    let mut output = 0u64;
    let elapsed = reference.timestamp.checked_sub(u64_at(&pair, 56))?;
    if elapsed >= u64::from(u16_at(&pair, 10)) {
        pair[48..52].copy_from_slice(&active.to_le_bytes());
        let reference = if elapsed < u64::from(u16_at(&pair, 12)) {
            u32_at(&pair, 40) * u32::from(u16_at(&pair, 14)) / 10_000
        } else {
            0
        };
        pair[44..48].copy_from_slice(&reference.to_le_bytes());
    }
    for _ in 0..reference.max_steps {
        if left == 0 {
            break;
        }
        let mut array_index = i64::from(active.div_euclid(70));
        let mut bin = active;
        let (array, offset) = loop {
            if let Some((_, raw)) = reference
                .arrays
                .iter()
                .find(|(index, _)| *index == array_index)
            {
                let slot = bin.rem_euclid(70) as usize;
                active = bin;
                break (raw, 56 + slot * xone_domain::meteora::BIN_SIZE);
            }
            array_index += i64::from(direction);
            bin = (array_index * 70 + if zero { 69 } else { 0 }) as i32;
            if !(-512..=511).contains(&array_index) {
                return Some((output, false));
            }
        };
        let mm = u64_at(array, offset + if zero { 8 } else { 0 });
        let matches = array[offset + 140] == u8::from(!zero);
        let processed = if matches {
            u64_at(array, offset + 128)
        } else {
            0
        };
        let open = if matches {
            u64_at(array, offset + 112)
        } else {
            0
        };
        if mm > 0 || processed > 0 || open > 0 {
            let distance = i64::from(i32_at(&pair, 48)).abs_diff(i64::from(active));
            let volatility = (u64::from(u32_at(&pair, 44)) + distance * 10_000)
                .min(u64::from(u32_at(&pair, 20))) as u32;
            pair[40..44].copy_from_slice(&volatility.to_le_bytes());
            let price = u128::from_le_bytes(array[offset + 16..offset + 32].try_into().unwrap());
            let rate = fee_rate_ref(&pair);
            let estimated_fee = ceil_ref(u128::from(left) * rate, F) as u64;
            let mut budget = left.checked_sub(estimated_fee)?;
            let mut net = 0u64;
            let mut delivered = 0u64;
            for capacity in [mm, processed, open] {
                if budget == 0 {
                    break;
                }
                let maximum = amount_in_ref(capacity, price, zero)?;
                let used = budget.min(maximum);
                let out = amount_out_ref(used, price, zero)?.min(capacity);
                net = net.checked_add(used)?;
                delivered = delivered.checked_add(out)?;
                budget -= used;
            }
            let fee = if budget > 0 {
                ceil_ref(u128::from(net) * rate, F - rate) as u64
            } else {
                estimated_fee
            };
            let used = if budget > 0 {
                net.checked_add(fee)?
            } else {
                left
            };
            left = left.checked_sub(used)?;
            output = output.checked_add(delivered)?;
        }
        if left > 0 {
            active = active.checked_add(direction)?;
        }
    }
    // ExactIn must consume the whole specified amount. Reaching the step or
    // array boundary with input left is the independent model's exhaustion
    // result, rather than a successful partial output.
    Some((output, left == 0))
}

fn reference_minimum_input(reference: &ReferencePool, target: u64, zero: bool) -> Option<u64> {
    let mut upper = 1u64;
    let mut lower = 0u64;
    let mut feasible = None;
    loop {
        let (output, used) = reference_exact_in_output(reference, upper, zero)?;
        if output >= target {
            if used {
                feasible = Some(upper);
            }
            break;
        }
        if !used {
            return None;
        }
        lower = upper;
        upper = upper.checked_mul(2)?;
    }
    while upper > lower + 1 {
        let middle = lower + (upper - lower) / 2;
        let (output, used) = reference_exact_in_output(reference, middle, zero)?;
        if output >= target && used {
            upper = middle;
            feasible = Some(middle);
        } else if output >= target {
            upper = middle;
        } else if !used {
            return None;
        } else {
            lower = middle;
        }
    }
    feasible
}

fn case(index: usize) -> (Pool, Amount, bool) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let entry = &fixture["cases"][index];
    let step = &entry["steps"][0];
    (
        serde_json::from_value(step["pool"].clone()).unwrap(),
        step["amount"].as_str().unwrap().parse().unwrap(),
        entry["zero_for_one"].as_bool().unwrap(),
    )
}

fn thin_to_active_bin(pool: &mut Pool) {
    let state = pool.meteora.as_mut().unwrap();
    let pair = hex::decode(&state.pair_data).unwrap();
    let active = xone_domain::meteora::i32_at(&pair, 76);
    for array in state.bin_arrays.iter_mut() {
        let mut raw = hex::decode(&array.data).unwrap();
        for index in 0..70 {
            if (array.index * 70 + index as i64) as i32 != active {
                let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
                raw[offset..offset + 16].fill(0);
            }
        }
        array.data = hex::encode(raw);
    }
}

fn assert_minimum_exact_in(index: usize) {
    let (pool, target, zero) = case(index);
    let quote = quote_exact_out(&pool, &target, zero)
        .unwrap_or_else(|error| panic!("case {index} did not get a fallback quote: {error}"));
    assert!(quote.amount_out >= target, "case {index} underdelivered");

    // The returned post-state and output are from the real swap2 replay.
    let replay = quote_exact_in(&pool, &quote.amount_in, zero).unwrap();
    assert_eq!(
        replay.amount_out, quote.amount_out,
        "case {index} output replay"
    );
    assert_eq!(
        replay.next_pool, quote.next_pool,
        "case {index} state replay"
    );

    // The search's local minimality guarantee is explicit and executable.
    let previous = Amount((&quote.amount_in.0 - 1u8).into());
    assert!(
        quote.amount_in > Amount::zero()
            && quote_exact_in(&pool, &previous, zero).map_or(true, |q| q.amount_out < target),
        "case {index} x-1 reaches target"
    );
}

#[test]
fn two_order_layers_fall_back_to_swap2_minimum_input() {
    // Case 77 has MM + processed order liquidity and the deployed exact-out
    // instruction rejects target 2999 at the layer boundary.
    assert_minimum_exact_in(77);
}

#[test]
fn three_order_layers_fall_back_to_swap2_minimum_input() {
    // Case 89 has MM + processed + open order liquidity and the same boundary
    // rejection across all three layers.
    assert_minimum_exact_in(89);
}

#[test]
fn thin_pools_classify_overlarge_probes_and_recover_known_targets() {
    for (index, target, expected_input, expected_output) in [
        (60usize, 3095u64, 2160u64, 3095u64),
        (60usize, 3590u64, 2506u64, 3591u64),
        (63usize, 2867u64, 2002u64, 2868u64),
    ] {
        let (mut pool, _, zero) = case(index);
        thin_to_active_bin(&mut pool);
        let (quote, fallback) = quote_exact_out_with_mode(&pool, &Amount(target.into()), zero)
            .unwrap_or_else(|error| panic!("case {index} target {target}: {error}"));
        assert!(fallback, "case {index} did not use ExactIn fallback");
        assert_eq!(quote.amount_in, Amount(expected_input.into()));
        assert!(quote.amount_out >= Amount(target.into()));
        assert_eq!(quote.amount_out, Amount(expected_output.into()));
        let replay = quote_exact_in(&pool, &quote.amount_in, zero).unwrap();
        assert_eq!(replay.amount_out, quote.amount_out);
        assert_eq!(replay.next_pool, quote.next_pool);
    }
}

#[derive(Clone, Copy)]
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 7;
        self.0 ^= self.0 >> 9;
        self.0 ^= self.0 << 8;
        self.0
    }
}

fn maximum_order_layers(pool: &Pool, zero: bool) -> usize {
    let state = pool.meteora.as_ref().unwrap();
    state
        .bin_arrays
        .iter()
        .flat_map(|array| {
            let raw = hex::decode(&array.data).unwrap();
            (0..70).map(move |index| {
                let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
                if offset + 141 > raw.len() || raw[offset + 140] != u8::from(!zero) {
                    return 0;
                }
                let read = |at| u64::from_le_bytes(raw[at..at + 8].try_into().unwrap());
                let mm = read(offset + if zero { 8 } else { 0 });
                let processed = read(offset + 128);
                let open = read(offset + 112);
                [mm, processed, open]
                    .into_iter()
                    .filter(|amount| *amount > 0)
                    .count()
            })
        })
        .max()
        .unwrap_or(0)
}

fn zero_fee(pool: &Pool) -> Pool {
    let mut pool = pool.clone();
    let state = pool.meteora.as_mut().unwrap();
    let mut pair = hex::decode(&state.pair_data).unwrap();
    pair[8..10].copy_from_slice(&0u16.to_le_bytes());
    pair[16..20].copy_from_slice(&0u32.to_le_bytes());
    state.pair_data = hex::encode(pair);
    pool
}

fn run_random_targets(no_fee: bool) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let mut groups: [[Vec<Pool>; 2]; 3] =
        std::array::from_fn(|_| std::array::from_fn(|_| Vec::new()));
    for case in fixture["cases"].as_array().unwrap() {
        let zero = case["zero_for_one"].as_bool().unwrap();
        let pool: Pool = serde_json::from_value(case["steps"][0]["pool"].clone()).unwrap();
        let layers = maximum_order_layers(&pool, zero);
        if (1..=3).contains(&layers) {
            groups[layers - 1][usize::from(!zero)].push(pool);
        }
    }
    let mut rng = Rng(0x4d6574656f7261);
    let mut fallback_count = 0usize;
    for (layer_index, directions) in groups.iter().enumerate() {
        for (direction_index, pools) in directions.iter().enumerate() {
            assert!(
                !pools.is_empty(),
                "missing layer {} direction {}",
                layer_index + 1,
                direction_index
            );
            let zero = direction_index == 0;
            let mut samples = 0;
            while samples < 200 {
                let original = &pools[(rng.next() as usize) % pools.len()];
                let owned;
                let pool = if no_fee {
                    owned = zero_fee(original);
                    &owned
                } else {
                    original
                };
                let reference = reference_pool(pool).expect("reference state");
                let input = 1 + rng.next() % 10_000;
                let reference_output = match reference_exact_in_output(&reference, input, zero) {
                    Some((output, true)) if output > 0 => output,
                    _ => continue,
                };
                let target: Amount = reference_output.to_string().parse().unwrap();
                match quote_exact_in(pool, &input.to_string().parse().unwrap(), zero) {
                    Ok(quote) if quote.amount_out >= target => (),
                    Ok(quote) => panic!(
                        "independent reference overestimated layer {} direction {} input {} reference {} production {} pool {}",
                        layer_index + 1,
                        direction_index,
                        input,
                        target,
                        quote.amount_out,
                        pool.pool_id
                    ),
                    Err(error) => panic!(
                        "independent reference accepted but production rejected layer {} direction {} input {}: {error}",
                        layer_index + 1,
                        direction_index,
                        input
                    ),
                };
                let (exact_out, mode) = quote_exact_out_with_mode(pool, &target, zero)
                    .unwrap_or_else(|error| {
                        panic!(
                            "layer {} direction {} sample {} target {}: {error}",
                            layer_index + 1,
                            direction_index,
                            samples,
                            target
                        )
                    });
                assert!(exact_out.amount_out >= target);
                let reference_minimum = reference_minimum_input(&reference, reference_output, zero)
                    .expect("independent reference must find its generated target");
                assert!(reference_minimum > 0);
                assert_eq!(
                    exact_out.amount_in,
                    Amount(reference_minimum.into()),
                    "layer {} direction {} sample {} reference minimum",
                    layer_index + 1,
                    direction_index,
                    samples
                );
                assert!(
                    reference_exact_in_output(&reference, reference_minimum - 1, zero)
                        .map(|(output, _)| output)
                        .unwrap_or(0)
                        < reference_output
                );
                let previous = Amount((&exact_out.amount_in.0 - 1u8).into());
                assert!(
                    exact_out.amount_in > Amount::zero()
                        && quote_exact_in(pool, &previous, zero)
                            .map_or(true, |quote| quote.amount_out < target),
                    "layer {} direction {} sample {} target {} input {}",
                    layer_index + 1,
                    direction_index,
                    samples,
                    target,
                    exact_out.amount_in
                );
                if mode {
                    fallback_count += 1;
                }
                samples += 1;
            }
        }
    }
    eprintln!("orders random no_fee={no_fee} fallback_count={fallback_count} samples=1200");
}

fn put64(raw: &mut [u8], offset: usize, value: u64) {
    raw[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn put128(raw: &mut [u8], offset: usize, value: u128) {
    raw[offset..offset + 16].copy_from_slice(&value.to_le_bytes());
}

fn log_amount(rng: &mut Rng) -> u64 {
    let exponent = (rng.next() % 10) as u32;
    let base = 10u64.pow(exponent);
    base + rng.next() % base
}

fn shift_small_pool(pool: &mut Pool, shift: i64) {
    if shift == 0 {
        return;
    }
    let pool_id = pool.pool_id.clone();
    let pool_key = xone_domain::meteora::pubkey(&pool_id).unwrap();
    let state = pool.meteora.as_mut().unwrap();
    let mut pair = hex::decode(&state.pair_data).unwrap();
    let active = xone_domain::meteora::i32_at(&pair, 76) + 70 * shift as i32;
    let reference = xone_domain::meteora::i32_at(&pair, 48) + 70 * shift as i32;
    pair[48..52].copy_from_slice(&reference.to_le_bytes());
    pair[76..80].copy_from_slice(&active.to_le_bytes());
    let step = xone_domain::meteora::u16_at(&pair, 80);
    let mut bitmap = vec![0u8; 128];
    for array in state.bin_arrays.iter_mut() {
        array.index += shift;
        let bit = (array.index + 512) as usize;
        bitmap[bit / 8] |= 1 << (bit % 8);
        let mut raw = hex::decode(&array.data).unwrap();
        raw[8..16].copy_from_slice(&array.index.to_le_bytes());
        array.address = xone_domain::meteora::pda(
            &[b"bin_array", &pool_key, &array.index.to_le_bytes()],
            xone_domain::meteora::PROGRAM,
        )
        .unwrap();
        for index in 0..70 {
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE + 16;
            if xone_domain::meteora::u128_at(&raw, offset) != 0 {
                let price =
                    xone_domain::meteora::bin_price((array.index * 70 + index as i64) as i32, step)
                        .unwrap();
                raw[offset..offset + 16].copy_from_slice(&price.to_le_bytes());
            }
        }
        array.data = hex::encode(raw);
    }
    pair[584..712].copy_from_slice(&bitmap);
    state.pair_data = hex::encode(pair);
}

fn small_pool(base: &Pool, zero: bool, layers: usize, shift: i64, rng: &mut Rng) -> Pool {
    let mut pool = base.clone();
    shift_small_pool(&mut pool, shift);
    let state = pool.meteora.as_mut().unwrap();
    let pair = hex::decode(&state.pair_data).unwrap();
    let active = xone_domain::meteora::i32_at(&pair, 76);
    let direction = if zero { -1 } else { 1 };
    let mut sums = [0u64; 2];
    for array in state.bin_arrays.iter_mut() {
        let mut raw = hex::decode(&array.data).unwrap();
        for index in 0..70 {
            let bin = (array.index * 70 + index as i64) as i32;
            // `layers` is the number of consecutive active bins in this
            // small-pool family.  Every retained bin has the three deployed
            // order buckets, which keeps each family capable of exercising a
            // layer-boundary fallback while still covering one, two, and
            // three-bin pools.
            let kept = (0..layers).any(|distance| active + direction * distance as i32 == bin);
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
            if !kept {
                raw[offset..offset + 16].fill(0);
                raw[offset + 112..offset + 144].fill(0);
                continue;
            }
            let price = xone_domain::meteora::bin_price(bin, u16_at(&pair, 80)).unwrap();
            put128(&mut raw, offset + 16, price);
            raw[offset + 140] = u8::from(!zero);
            let mm = log_amount(rng).min(1_000_000_000);
            let input_offset = offset + if zero { 8 } else { 0 };
            let output_offset = offset + if zero { 0 } else { 8 };
            put64(&mut raw, input_offset, mm);
            put64(&mut raw, output_offset, 0);
            put64(&mut raw, offset + 112, log_amount(rng));
            put64(&mut raw, offset + 128, log_amount(rng));
            let supply = u128::from(mm.max(1) + 1) << 64;
            put128(&mut raw, offset + 32, supply);
        }
        for index in 0..70 {
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
            sums[0] = sums[0].saturating_add(u64_at(&raw, offset));
            sums[1] = sums[1].saturating_add(u64_at(&raw, offset + 8));
            if raw[offset + 140] == u8::from(!zero) {
                let order = u64_at(&raw, offset + 112).saturating_add(u64_at(&raw, offset + 128));
                sums[usize::from(raw[offset + 140] == 0)] =
                    sums[usize::from(raw[offset + 140] == 0)].saturating_add(order);
            }
        }
        array.data = hex::encode(raw);
    }
    let fee0 = u64_at(&pair, 216);
    let fee1 = u64_at(&pair, 224);
    let raw_vault0 = sums[0].saturating_add(fee0).saturating_add(1);
    let raw_vault1 = sums[1].saturating_add(fee1).saturating_add(1);
    // Keep the generated small pools in the deployed fee range while making
    // layer-boundary rounding observable in a short deterministic test.
    let mut pair = pair;
    pair[8..10].copy_from_slice(&40_000u16.to_le_bytes());
    state.pair_data = hex::encode(pair);
    state.raw_vault0 = raw_vault0;
    state.raw_vault1 = raw_vault1;
    pool.reserve0 = Amount(raw_vault0.into());
    pool.reserve1 = Amount(raw_vault1.into());
    pool
}

fn small_pool_targets(pool: &Pool, zero: bool) -> Vec<u64> {
    let state = pool.meteora.as_ref().unwrap();
    let mut total = 0u64;
    let mut layers = Vec::new();
    for array in &state.bin_arrays {
        let raw = hex::decode(&array.data).unwrap();
        for index in 0..70 {
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
            if raw[offset + 140] != u8::from(!zero)
                || u128::from_le_bytes(raw[offset + 16..offset + 32].try_into().unwrap()) == 0
            {
                continue;
            }
            let mut cumulative = 0u64;
            for amount in [
                u64_at(&raw, offset + if zero { 8 } else { 0 }),
                u64_at(&raw, offset + 128),
                u64_at(&raw, offset + 112),
            ] {
                cumulative = cumulative.saturating_add(amount);
                if amount > 0 {
                    layers.push(cumulative);
                }
            }
            total = total.saturating_add(cumulative);
        }
    }
    let mut targets = vec![1, total.saturating_sub(1).max(1), total.max(1)];
    for boundary in layers {
        for delta in [-2i64, -1, 0, 1, 2] {
            let target = (boundary as i128 + i128::from(delta)).clamp(1, i128::from(total));
            targets.push(target as u64);
        }
    }
    targets
}

fn set_order_capacities(pool: &mut Pool, zero: bool, mm: u64, processed: u64, open: u64) {
    let state = pool.meteora.as_mut().unwrap();
    let mut sums = [0u64; 2];
    for array in state.bin_arrays.iter_mut() {
        let mut raw = hex::decode(&array.data).unwrap();
        for index in 0..70 {
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
            if raw[offset + 140] != u8::from(!zero)
                || u128::from_le_bytes(raw[offset + 16..offset + 32].try_into().unwrap()) == 0
            {
                continue;
            }
            put64(&mut raw, offset + if zero { 8 } else { 0 }, mm);
            put64(&mut raw, offset + if zero { 0 } else { 8 }, 0);
            put64(&mut raw, offset + 112, open);
            put64(&mut raw, offset + 128, processed);
            put128(
                &mut raw,
                offset + 32,
                u128::from(mm.saturating_add(1)) << 64,
            );
        }
        for index in 0..70 {
            let offset = 56 + index * xone_domain::meteora::BIN_SIZE;
            sums[0] = sums[0].saturating_add(u64_at(&raw, offset));
            sums[1] = sums[1].saturating_add(u64_at(&raw, offset + 8));
            if raw[offset + 140] == u8::from(!zero) {
                sums[usize::from(raw[offset + 140] == 0)] = sums
                    [usize::from(raw[offset + 140] == 0)]
                .saturating_add(open)
                .saturating_add(processed);
            }
        }
        array.data = hex::encode(raw);
    }
    let pair = hex::decode(&state.pair_data).unwrap();
    let raw_vault0 = sums[0].saturating_add(u64_at(&pair, 216)).saturating_add(1);
    let raw_vault1 = sums[1].saturating_add(u64_at(&pair, 224)).saturating_add(1);
    state.raw_vault0 = raw_vault0;
    state.raw_vault1 = raw_vault1;
    pool.reserve0 = Amount(raw_vault0.into());
    pool.reserve1 = Amount(raw_vault1.into());
}

fn exhaustive_reference_minimum(
    reference: &ReferencePool,
    target: u64,
    zero: bool,
    known_upper: u64,
) -> (Option<u64>, usize, usize, u64) {
    let mut minimum = None;
    let mut pairs = 0;
    let mut nonmonotonic = 0;
    let mut max_drop = 0;
    let mut previous = 0;
    for input in 1..=known_upper {
        let (output, used) = reference_exact_in_output(reference, input, zero).unwrap();
        if input > 1 {
            pairs += 1;
            if output < previous {
                nonmonotonic += 1;
                max_drop = max_drop.max(previous - output);
            }
        }
        previous = output;
        if minimum.is_none() && used && output >= target {
            minimum = Some(input);
        }
    }
    (minimum, pairs, nonmonotonic, max_drop)
}

fn run_small_pool_group(layer: usize, direction: usize) {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let zero = direction == 0;
    let base: Pool = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find_map(|case| {
            let pool: Pool = serde_json::from_value(case["steps"][0]["pool"].clone()).ok()?;
            (case["zero_for_one"].as_bool()? == zero
                && maximum_order_layers(&pool, zero) == layer + 1)
                .then_some(pool)
        })
        .expect("fixture layer and direction");
    let mut rng = Rng(0x736d616c6c706f6f ^ ((layer * 2 + direction) as u64));
    let mut fallback = 0;
    let mut normal = 0;
    let mut pool_rounds = 0;
    let mut monotonic_pairs = 0usize;
    let mut nonmonotonic_pairs = 0usize;
    let mut max_drop = 0u64;
    let mut max_input_gap = 0u64;
    while fallback < 100 || normal < 100 {
        pool_rounds += 1;
        assert!(pool_rounds <= 200, "small pool sampling stalled");
        let shift = (rng.next() % 7) as i64 - 3;
        let pool = small_pool(&base, zero, layer + 1, shift, &mut rng);
        if pool.validate().is_err() {
            continue;
        }
        let candidates = small_pool_targets(&pool, zero);
        let reference = reference_pool(&pool).expect("reference state");
        let total = *candidates.iter().max().unwrap();
        let mut targets = candidates;
        while targets.len() < 220 {
            targets.push(1 + rng.next() % total);
        }
        let mut pool_fallback = 0;
        let mut pool_normal = 0;
        for target in targets {
            if pool_fallback >= 10 && pool_normal >= 10 {
                break;
            }
            if fallback >= 100 && normal >= 100 {
                break;
            }
            let reference_minimum = reference_minimum_input(&reference, target, zero);
            let production = quote_exact_out_with_mode(&pool, &Amount(target.into()), zero);
            let (quote, mode, reference_minimum) = match (reference_minimum, production) {
                (Some(reference_minimum), Ok((quote, mode))) => {
                    assert!(quote.amount_out >= Amount(target.into()));
                    assert_eq!(quote.amount_in, Amount(reference_minimum.into()));
                    (quote, mode, reference_minimum)
                }
                (Some(_), Err(error)) => panic!(
                    "reference reachable but production rejected layer {} direction {} target {}: {error}",
                    layer + 1,
                    direction,
                    target
                ),
                (None, Ok(_)) => panic!(
                    "reference unreachable but production quoted layer {} direction {} target {}",
                    layer + 1,
                    direction,
                    target
                ),
                (None, Err(_)) => continue,
            };
            if mode && (fallback >= 100 || pool_fallback >= 10)
                || !mode && (normal >= 100 || pool_normal >= 10)
            {
                continue;
            }
            if reference_minimum <= 5_000 {
                assert!(
                    reference_minimum == 1
                        || reference_exact_in_output(&reference, reference_minimum - 1, zero)
                            .map(|(output, _)| output)
                            .unwrap_or(0)
                            < target
                );
            }
            if mode {
                fallback += 1;
                pool_fallback += 1;
            } else {
                assert_eq!(quote.amount_out, Amount(target.into()));
                normal += 1;
                pool_normal += 1;
            }
            if reference_minimum <= 5_000 && (fallback + normal) % 10 == 0 {
                let (exhaustive, pairs, nonmonotonic, drop) =
                    exhaustive_reference_minimum(&reference, target, zero, reference_minimum);
                assert_eq!(
                    Some(reference_minimum),
                    exhaustive,
                    "reference minimum layer {} direction {} target {}",
                    layer + 1,
                    direction,
                    target
                );
                monotonic_pairs += pairs;
                nonmonotonic_pairs += nonmonotonic;
                max_drop = max_drop.max(drop);
                max_input_gap = max_input_gap
                    .max(quote.amount_in.0.to_u64().unwrap_or(u64::MAX) - reference_minimum);
            }
        }
    }
    assert!(
        fallback >= 100,
        "layer {} direction {} fallback count {}",
        layer + 1,
        direction,
        fallback
    );
    assert!(
        pool_rounds >= 10,
        "layer {} direction {} used only {} pools",
        layer + 1,
        direction,
        pool_rounds
    );
    eprintln!(
        "small-pool layer={} direction={} samples={} fallback={} nonmonotonic={}/{} max_drop={} max_input_gap={}",
        layer + 1,
        direction,
        fallback + normal,
        fallback,
        nonmonotonic_pairs,
        monotonic_pairs,
        max_drop,
        max_input_gap
    );
}

#[test]
fn fixed_seed_small_pools_layer1_zero() {
    run_small_pool_group(0, 0);
}
#[test]
fn fixed_seed_small_pools_layer1_one() {
    run_small_pool_group(0, 1);
}
#[test]
fn fixed_seed_small_pools_layer2_zero() {
    run_small_pool_group(1, 0);
}
#[test]
fn fixed_seed_small_pools_layer2_one() {
    run_small_pool_group(1, 1);
}
#[test]
fn fixed_seed_small_pools_layer3_zero() {
    run_small_pool_group(2, 0);
}
#[test]
fn fixed_seed_small_pools_layer3_one() {
    run_small_pool_group(2, 1);
}

#[test]
fn fixed_seed_random_targets_cover_all_layer_counts_and_directions() {
    run_random_targets(false);
}

#[test]
fn fixed_seed_random_no_fee_targets_cover_all_layer_counts_and_directions() {
    run_random_targets(true);
}

#[test]
fn fixed_hole_target_15_uses_input_four() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978);
    let mut pool = small_pool(&base, true, 3, 1, &mut rng);
    set_order_capacities(&mut pool, true, 1, 6, 9);
    let reference = reference_pool(&pool).unwrap();
    assert_eq!(reference_minimum_input(&reference, 15, true), Some(4));
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(15u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(4u64.into()));
    assert!(quote.amount_out >= Amount(15u64.into()));
}

#[test]
fn fixed_hole_target_137_uses_input_forty_two() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978);
    let mut pool = small_pool(&base, true, 3, 1, &mut rng);
    set_order_capacities(&mut pool, true, 1, 6, 7);
    let reference = reference_pool(&pool).unwrap();
    assert_eq!(reference_minimum_input(&reference, 137, true), Some(42));
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(137u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(42u64.into()));
    assert!(quote.amount_out >= Amount(137u64.into()));
}

#[test]
fn fixed_hole_target_1685_uses_input_seventeen() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978 ^ 3);
    let mut pool = small_pool(&base, true, 3, 3, &mut rng);
    set_order_capacities(&mut pool, true, 9, 20, 800);
    let reference = reference_pool(&pool).unwrap();
    assert_eq!(reference_minimum_input(&reference, 1685, true), Some(17));
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(1685u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(17u64.into()));
    assert!(quote.amount_out >= Amount(1685u64.into()));
}

#[test]
fn fixed_hole_target_1020_uses_input_thirteen() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978 ^ 3);
    let mut pool = small_pool(&base, true, 3, 3, &mut rng);
    set_order_capacities(&mut pool, true, 1, 6, 500);
    let reference = reference_pool(&pool).unwrap();
    assert_eq!(reference_minimum_input(&reference, 1020, true), Some(13));
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(1020u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(13u64.into()));
    assert!(quote.amount_out >= Amount(1020u64.into()));
}

#[test]
fn hole_before_target_remains_too_small() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978);
    let mut pool = small_pool(&base, true, 3, 1, &mut rng);
    set_order_capacities(&mut pool, true, 1, 6, 9);
    assert_eq!(
        quote_exact_in(&pool, &Amount(6u64.into()), true)
            .unwrap_err()
            .0,
        "METEORA_INSUFFICIENT_OUTPUT"
    );
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(20u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(8u64.into()));
    assert!(quote.amount_out >= Amount(20u64.into()));
}

#[test]
fn step_budget_probe_is_classified_as_overlarge() {
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/meteora-orders-exact-out.json"
    ))
    .unwrap();
    let base: Pool =
        serde_json::from_value(fixture["cases"][89]["steps"][0]["pool"].clone()).unwrap();
    let mut rng = Rng(0x686f6c655f666978);
    let mut pool = small_pool(&base, true, 3, 1, &mut rng);
    set_order_capacities(&mut pool, true, 1, 6, 9);
    pool.meteora.as_mut().unwrap().max_steps = 1;
    let reference = reference_pool(&pool).unwrap();
    assert_eq!(reference_minimum_input(&reference, 15, true), Some(4));
    let (quote, mode) = quote_exact_out_with_mode(&pool, &Amount(15u64.into()), true).unwrap();
    assert!(mode);
    assert_eq!(quote.amount_in, Amount(4u64.into()));
    assert!(quote.amount_out >= Amount(15u64.into()));
}
