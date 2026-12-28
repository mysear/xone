//! Pinned Raydium corpus replay. The generated cases are only an oracle for the
//! independent model, so this module never feeds production output back into
//! the model and compares the complete typed post-pool on every successful
//! case.
use num_bigint::BigUint;
use num_traits::Zero;
use serde_json::Value;
use xone_domain::{raydium_clmm::RaydiumCLMMLimitOrders, Amount, Pool};
use xone_protocol_math::{exact_out, raydium_clmm, Swap};

fn fixture(path: &str) -> Value {
    let bytes = std::fs::read(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../test/contracts/")
            .join(path),
    )
    .unwrap_or_else(|e| panic!("read {path}: {e}"));
    serde_json::from_slice(&bytes).unwrap_or_else(|e| panic!("parse {path}: {e}"))
}

fn check_case(p: &Pool, amount: &Amount, left: bool, exact_in_mode: bool, expected: &Value) {
    let before = p.clone();
    let result = if exact_in_mode {
        raydium_clmm::quote_exact_in(p, amount, left)
    } else {
        exact_out::quote_exact_out(p, amount, left).map(|q| Swap {
            amount_out: q.amount_out,
            consumed_in: q.amount_in,
            remaining_in: Amount::zero(),
            next_pool: q.next_pool,
        })
    };
    assert_eq!(p, &before, "caller pool was mutated");
    let reverted = expected.get("reverted").and_then(Value::as_bool) == Some(true);
    let reference = super::quote(p, amount, left, exact_in_mode);
    match (reverted, result, reference) {
        (true, Err(actual), Err(reference)) => {
            assert_eq!(actual, reference, "independent rejection")
        }
        (true, Err(actual), Ok(_)) => {
            panic!("reference succeeded while production rejected: {actual}")
        }
        (true, Ok(q), _) => panic!("expected rejection, got {q:?}"),
        (false, Err(e), _) => panic!("oracle success rejected: {e}"),
        (false, Ok(q), Ok(reference)) => {
            assert_eq!(reference.amount_out, q.amount_out, "independent amount_out");
            assert_eq!(
                reference.consumed_in, q.consumed_in,
                "independent consumed_in"
            );
            assert_eq!(
                reference.remaining_in, q.remaining_in,
                "independent remaining_in"
            );
            assert_eq!(
                reference.next_pool, q.next_pool,
                "independent complete next_pool"
            );
            if let Some(out) = expected.get("amount_out").and_then(Value::as_str) {
                assert_eq!(q.amount_out.to_string(), out);
                assert_eq!(q.consumed_in, *amount);
            }
            if let Some(out) = expected.get("output").and_then(Value::as_str) {
                assert_eq!(q.amount_out.to_string(), out);
            }
            if let Some(input) = expected.get("consumed").and_then(Value::as_str) {
                assert_eq!(q.consumed_in.to_string(), input);
            }
            assert!(q.remaining_in.0.is_zero());
            if let Some(after) = expected.get("next_pool") {
                let want: Pool = serde_json::from_value(after.clone()).unwrap();
                assert_eq!(q.next_pool, want);
            }
            if let Some(after) = expected.get("after") {
                let want: Pool = serde_json::from_value(after.clone()).unwrap();
                assert_eq!(q.next_pool, want);
            }
        }
        (false, Ok(_), Err(e)) => panic!("independent reference rejected: {e}"),
    }
}

fn replay(path: &str, min_cases: usize, exact_in_mode: bool) -> usize {
    let f = fixture(path);
    let cases = f["cases"].as_array().unwrap();
    assert!(cases.len() >= min_cases, "{path}: {} cases", cases.len());
    let mut success = 0;
    for c in cases {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let left = c
            .get("zero_for_one")
            .or_else(|| c.get("zeroForOne"))
            .and_then(Value::as_bool)
            .unwrap();
        let n = c
            .get("input")
            .or_else(|| c.get("amount"))
            .or_else(|| c.get("target"))
            .and_then(Value::as_str)
            .unwrap()
            .parse::<Amount>()
            .unwrap();
        let expected = c.get("expected").unwrap_or(c);
        check_case(&p, &n, left, exact_in_mode, expected);
        if expected.get("reverted").and_then(Value::as_bool) != Some(true) {
            success += 1;
        }
    }
    eprintln!(
        "ray pinned {path}: {} cases, {success} successes",
        cases.len()
    );
    cases.len()
}

fn mutate_independent(base: &Pool, rng: &mut super::super::Rng) -> Pool {
    let mut p = base.clone();
    let token_fee = p.protocol == "raydium-clmm-token-fee";
    let trade_fee_rate = {
        let s = p.raydium_clmm.as_mut().unwrap();
        s.bank_slot = s.bank_slot.saturating_add(rng.range(0, 10_000));
        s.bank_unix_timestamp = s.bank_unix_timestamp.saturating_add(rng.range(0, 1_000));
        s.raw_vault0 = 1_000_000_000_000_000u64.saturating_add(rng.range(0, 1_000_000_000));
        s.raw_vault1 = 1_000_000_000_000_000u64.saturating_add(rng.range(0, 1_000_000_000));
        // Keep the active book in the same order of magnitude as the generated
        // amounts.  The tick gross values below remain independently generated,
        // while this field controls the live segment used by the swap.
        s.liquidity = super::super::amount(rng.log(1_000_000_000, 1_000_000_000_000));
        let array = 3.min(s.tick_arrays.len() - 1);
        let tick_index = rng.range(1, (s.tick_arrays[array].ticks.len() - 1) as u64) as usize;
        let current_tick = s.tick_arrays[array].ticks[tick_index].tick;
        s.tick_current = current_tick;
        s.sqrt_price_x64 = super::super::amount(super::super::price(true, current_tick));
        let delta = rng.log(1, 100_000);
        let net_array = 0;
        if let Some(t) = s.tick_arrays[net_array].ticks.get_mut(0) {
            t.liquidity_gross = super::super::amount(delta);
            t.liquidity_net = delta.to_string();
        }
        if let Some(t) = s.tick_arrays[net_array].ticks.get_mut(1) {
            t.liquidity_gross = super::super::amount(delta);
            t.liquidity_net = (-i128::try_from(delta).unwrap()).to_string();
        }
        s.fee_growth_global0 = super::super::amount(rng.wide());
        s.fee_growth_global1 = super::super::amount(rng.wide());
        s.protocol_fees0 = rng.range(0, 1_000_000);
        s.protocol_fees1 = rng.range(0, 1_000_000);
        s.fund_fees0 = rng.range(0, 1_000_000);
        s.fund_fees1 = rng.range(0, 1_000_000);
        s.trade_fee_rate = rng.range(0, 99_999) as u32;
        s.trade_fee_rate
    };
    p.fee_numerator = u64::from(trade_fee_rate);
    {
        let s = p.raydium_clmm.as_mut().unwrap();
        if token_fee {
            s.collect_fee_on = if rng.bit() { 1 } else { 2 };
        }
        if let Some(d) = &mut s.dynamic_fee {
            d.volatility_accumulator = rng.range(0, u64::from(d.max_volatility_accumulator)) as u32;
            d.volatility_reference = rng.range(0, u64::from(d.volatility_accumulator)) as u32;
            d.dynamic_fee_control = rng.range(1, 100) as u32;
            d.last_update_timestamp = s.bank_unix_timestamp.saturating_sub(rng.range(0, 200));
        }
    }
    p.validate().unwrap();
    p
}

fn compare_random_case(p: &Pool, n: &Amount, left: bool, exact_in: bool) -> Option<Swap> {
    let reference = super::quote(p, n, left, exact_in);
    let actual = if exact_in {
        xone_protocol_math::quote_exact_in(p, n, left)
    } else {
        exact_out::quote_exact_out(p, n, left).map(|q| Swap {
            amount_out: q.amount_out,
            consumed_in: q.amount_in,
            remaining_in: Amount::zero(),
            next_pool: q.next_pool,
        })
    };
    match (reference, actual) {
        (Ok(r), Ok(a)) => {
            assert_eq!(r.amount_out, a.amount_out);
            assert_eq!(r.consumed_in, a.consumed_in);
            assert_eq!(r.remaining_in, a.remaining_in);
            assert_eq!(r.next_pool, a.next_pool);
            Some(a)
        }
        (Err(r), Err(a)) => {
            assert_eq!(r, a, "random rejection");
            None
        }
        (Err(r), Ok(_)) => panic!("reference rejected {r}, production succeeded"),
        (Ok(_), Err(a)) => panic!("reference succeeded, production rejected {a}"),
    }
}

fn one_tick_maximum(p: &mut Pool, left: bool, exact_in: bool) -> u64 {
    p.fee_numerator = 0;
    let s = p.raydium_clmm.as_mut().unwrap();
    s.trade_fee_rate = 0;
    // Make the adjacent initialized tick the reachable endpoint.  With one
    // step available, max is the exact boundary amount and max+1 must be
    // rejected by the same step budget.  This avoids a costly search while
    // preserving a real endpoint probe.
    s.max_steps = 1;
    if let Some(d) = &mut s.dynamic_fee {
        d.dynamic_fee_control = 1;
        d.max_volatility_accumulator = 0;
        d.volatility_accumulator = 0;
        d.volatility_reference = 0;
        d.tick_spacing_index_reference = s.tick_current.div_euclid(s.tick_spacing as i32);
        d.last_update_timestamp = s.bank_unix_timestamp;
    }
    // Avoid the zero-distance crossing when the random anchor itself is an
    // initialized tick.  Move one atom of tick space into the swap direction
    // while keeping the price and tick mutually consistent.
    let anchor = s.tick_current;
    s.tick_current = if left {
        anchor.saturating_add(3)
    } else {
        anchor.saturating_sub(3)
    };
    s.sqrt_price_x64 = super::super::amount(super::super::price(true, s.tick_current));
    let current = u128::try_from(&s.sqrt_price_x64.0).unwrap();
    let liquidity = u128::try_from(&s.liquidity.0).unwrap();
    let target_tick = s
        .tick_arrays
        .iter()
        .flat_map(|a| a.ticks.iter())
        .filter(|t| {
            !t.liquidity_gross.0.is_zero()
                || t.limit_orders
                    .as_ref()
                    .is_some_and(|o| o.orders_amount != 0 || o.part_filled_orders_remaining != 0)
        })
        .map(|t| t.tick)
        .filter(|tick| {
            if left {
                *tick < s.tick_current
            } else {
                *tick > s.tick_current
            }
        })
        .min_by_key(|tick| (tick.abs_diff(s.tick_current), *tick))
        .unwrap_or_else(|| panic!("no initialized endpoint from tick {}", s.tick_current));
    let target = super::super::price(true, target_tick);
    let (input, output) = super::super::deltas(left, liquidity, current, target);
    let n: u64 = (if exact_in {
        input.clone()
    } else {
        output.clone()
    })
    .try_into()
    .unwrap();
    p.validate().unwrap();
    n
}

fn limit_pool(
    base: &Pool,
    rng: &mut super::super::Rng,
    left: bool,
    category: usize,
) -> (Pool, i32) {
    let mut p = base.clone();
    p.protocol = "raydium-clmm-limit-orders".into();
    p.adapter_version = "raydium-clmm/6d7a0f82-spl-limit-orders-1".into();
    let s = p.raydium_clmm.as_mut().unwrap();
    s.dynamic_fee = None;
    s.reward_infos.clear();
    for a in &mut s.tick_arrays {
        for t in &mut a.ticks {
            t.reward_growths_outside.clear();
            t.limit_orders = None;
        }
    }
    let target = if left { -20 } else { 20 };
    let tick = s
        .tick_arrays
        .iter_mut()
        .flat_map(|a| a.ticks.iter_mut())
        .find(|t| t.tick == target)
        .unwrap_or_else(|| panic!("fixture lacks limit-order tick {target}"));
    let queued = rng.range(200, 20_000);
    let part = match category {
        0 => rng.range(1, queued.saturating_sub(1).max(1)),
        1 => 0,
        _ => rng.range(1, queued),
    };
    if category == 2 {
        // The same-tick multiple-order case is isolated from AMM liquidity.
        // Category 3 keeps the fixture's non-zero liquidity for the mixed
        // order/AMM case.
        tick.liquidity_gross = super::super::amount(0u64);
        tick.liquidity_net = "0".into();
    }
    tick.limit_orders = Some(RaydiumCLMMLimitOrders {
        order_phase: if part == 0 { 0 } else { rng.range(1, 10_000) },
        orders_amount: queued,
        part_filled_orders_remaining: part,
        unfilled_ratio_x64: super::super::amount(1u64 << 63),
    });
    p.validate().unwrap();
    (p, target)
}

#[test]
fn ray_limit_orders_random_partial_full_same_tick_and_amm_mix() {
    let base: Pool =
        serde_json::from_value(fixture("rayclmm-quotes.json")["base_pool"].clone()).unwrap();
    let mut rng = super::super::Rng(0x83f1_4a27);
    let mut counts = [[0usize; 2]; 4];
    let mut directions = [true, false];
    directions.swap(0, rng.range(0, 1) as usize);
    for left in directions {
        for category in 0..4 {
            while counts[category][usize::from(left)] < 30 {
                let (p, target) = limit_pool(&base, &mut rng, left, category);
                let before = p
                    .raydium_clmm
                    .as_ref()
                    .unwrap()
                    .tick_arrays
                    .iter()
                    .flat_map(|a| a.ticks.iter())
                    .find(|t| t.tick == target)
                    .unwrap()
                    .limit_orders
                    .as_ref()
                    .unwrap()
                    .clone();
                let s = p.raydium_clmm.as_ref().unwrap();
                let current = u128::try_from(&s.sqrt_price_x64.0).unwrap();
                let liquidity = u128::try_from(&s.liquidity.0).unwrap();
                let target_price = super::super::price(true, target);
                let amm_output: u64 = super::super::deltas(left, liquidity, current, target_price)
                    .1
                    .try_into()
                    .unwrap();
                let order_output = if category == 0 {
                    (before.part_filled_orders_remaining / 2).max(1)
                } else if category == 1 {
                    before.orders_amount + before.part_filled_orders_remaining
                } else {
                    ((before.orders_amount + before.part_filled_orders_remaining) / 2).max(1)
                };
                let estimate = amm_output.saturating_add(order_output);
                let mut accepted = None;
                for attempt in 0..2_000u64 {
                    let offset = (attempt + 1) / 2;
                    let n = super::super::amount(if attempt % 2 == 0 {
                        estimate.saturating_add(offset)
                    } else {
                        estimate.saturating_sub(offset)
                    });
                    if let Some(actual) = compare_random_case(&p, &n, left, false) {
                        let after = actual
                            .next_pool
                            .raydium_clmm
                            .as_ref()
                            .unwrap()
                            .tick_arrays
                            .iter()
                            .flat_map(|a| a.ticks.iter())
                            .find(|t| t.tick == target)
                            .unwrap()
                            .limit_orders
                            .as_ref();
                        let remaining =
                            after.map_or(0, |o| o.orders_amount + o.part_filled_orders_remaining);
                        let initial = before.orders_amount + before.part_filled_orders_remaining;
                        let matched = match category {
                            0 => remaining > 0 && remaining < initial,
                            1 => remaining == 0,
                            _ => remaining < initial,
                        };
                        if matched {
                            accepted = Some(actual);
                            break;
                        }
                    }
                }
                accepted.unwrap_or_else(|| {
                    panic!("no successful limit-order fill left={left} before={before:?}")
                });
                counts[category][usize::from(left)] += 1;
            }
        }
    }
    eprintln!("ray random limit-order categories partial/full/same-tick/mixed={counts:?}");
    assert!(counts.iter().all(|row| row.iter().all(|n| *n >= 30)));
}

#[test]
fn ray_limit_orders_exact_unfilled_boundary_random_both_directions() {
    let base: Pool =
        serde_json::from_value(fixture("rayclmm-quotes.json")["base_pool"].clone()).unwrap();
    let mut rng = super::super::Rng(0x9a71_04c2);
    let mut counts = [0usize; 2];
    for left in [true, false] {
        while counts[usize::from(left)] < 30 {
            let (mut p, target) = limit_pool(&base, &mut rng, left, 1);
            p.fee_numerator = 2500;
            let (candidate, target_order) = {
                let s = p.raydium_clmm.as_mut().unwrap();
                s.liquidity = super::super::amount(0u64);
                s.trade_fee_rate = 2500;
                let target_tick = s
                    .tick_arrays
                    .iter_mut()
                    .flat_map(|a| a.ticks.iter_mut())
                    .find(|t| t.tick == target)
                    .unwrap();
                let sqrt = super::super::price(true, target);
                let q64 = 1u128 << 64;
                let square = BigUint::from(sqrt) * BigUint::from(sqrt);
                let price = if left {
                    &square / q64
                } else {
                    (&square + (q64 - 1)) / q64
                };
                let (num, den) = if left {
                    (price.clone(), BigUint::from(q64))
                } else {
                    (BigUint::from(q64), price.clone())
                };
                let mut previous = 0u64;
                let mut found = None;
                for n in 2..2_000_000u64 {
                    let fee = (n * 2500).div_ceil(1_000_000);
                    let net = n - fee;
                    let output = u64::try_from((BigUint::from(net) * &num) / &den).unwrap();
                    if output > 100 && output == previous {
                        found = Some((n, output));
                        break;
                    }
                    previous = output;
                }
                let (n, queued) = found.expect("price must have a repeated output bucket");
                target_tick.limit_orders.as_mut().unwrap().orders_amount = queued;
                target_tick
                    .limit_orders
                    .as_mut()
                    .unwrap()
                    .part_filled_orders_remaining = 0;
                (super::super::amount(n), queued)
            };
            p.validate().unwrap();
            let q = compare_random_case(&p, &candidate, left, true)
                .expect("exact-unfilled boundary must succeed");
            assert_eq!(q.amount_out, super::super::amount(target_order));
            assert_eq!(q.consumed_in, candidate);
            let after = q.next_pool.raydium_clmm.as_ref().unwrap();
            let order = after
                .tick_arrays
                .iter()
                .flat_map(|a| a.ticks.iter())
                .find(|t| t.tick == target)
                .unwrap()
                .limit_orders
                .as_ref();
            assert!(order.is_none() || order.unwrap().orders_amount == 0);
            counts[usize::from(left)] += 1;
        }
    }
    eprintln!("ray exact-unfilled non-minimal boundary counts={counts:?}");
    assert_eq!(counts, [30, 30]);
}

fn ray_full_pool_random_profile(profile: usize, file: &str) {
    let mut rng = super::super::Rng(0x2e71_50ab_d3c4_918fu64.wrapping_add(profile as u64));
    let mut counts = [[0usize; 2]; 2];
    let mut crossed = [[0usize; 2]; 2];
    let mut crossed_twice = [[0usize; 2]; 2];
    let mut stopped_on_tick = [[0usize; 2]; 2];
    let mut endpoint_max_success = [[0usize; 2]; 2];
    let mut endpoint_max_minus_one = [[0usize; 2]; 2];
    let mut endpoint_over_rejected = [[0usize; 2]; 2];
    let base: Pool = serde_json::from_value(fixture(file)["base_pool"].clone()).unwrap();
    let mut modes = [0usize, 1usize];
    modes.swap(0, rng.range(0, 1) as usize);
    for exact_out in modes {
        // Shuffle a balanced direction stream and a balanced amount-kind
        // stream.  Direction, mode and amount are all drawn independently
        // of the counters and of each other.
        let mut directions = vec![true; 200];
        directions.extend(std::iter::repeat_n(false, 200));
        for i in (1..directions.len()).rev() {
            directions.swap(i, rng.range(0, i as u64) as usize);
        }
        let mut amount_kinds = vec![0u8; 400];
        for k in amount_kinds.iter_mut().take(60) {
            *k = 1;
        }
        for k in amount_kinds.iter_mut().skip(60).take(60) {
            *k = 2;
        }
        for i in (1..amount_kinds.len()).rev() {
            amount_kinds.swap(i, rng.range(0, i as u64) as usize);
        }
        // Preserve independent shuffled streams while balancing the
        // endpoint probes across both directions.
        for want_left in [true, false] {
            while directions
                .iter()
                .zip(&amount_kinds)
                .filter(|(d, k)| **d == want_left && **k == 1)
                .count()
                < 30
            {
                let from = directions
                    .iter()
                    .zip(&amount_kinds)
                    .position(|(d, k)| *d == want_left && *k == 0)
                    .unwrap();
                let to = directions
                    .iter()
                    .zip(&amount_kinds)
                    .position(|(d, k)| *d != want_left && *k == 1)
                    .unwrap();
                amount_kinds.swap(from, to);
            }
        }
        for (left, kind) in directions.into_iter().zip(amount_kinds) {
            let mut p = mutate_independent(&base, &mut rng);
            let exact_in_mode = exact_out == 0;
            let n = if kind == 0 {
                super::super::amount(rng.log(10_000, 500_000))
            } else if kind == 1 {
                let max = one_tick_maximum(&mut p, left, exact_in_mode);
                let max_result = compare_random_case(
                        &p,
                        &super::super::amount(max),
                        left,
                        exact_in_mode,
                    )
                    .unwrap_or_else(|| {
                        panic!("endpoint rejected profile={profile} mode={exact_out} left={left} max={max} reference={:?} tick={} price={} liq={} steps={}",
                            super::quote(&p, &super::super::amount(max), left, exact_in_mode).unwrap_err(),
                            p.raydium_clmm.as_ref().unwrap().tick_current,
                            p.raydium_clmm.as_ref().unwrap().sqrt_price_x64,
                            p.raydium_clmm.as_ref().unwrap().liquidity,
                            p.raydium_clmm.as_ref().unwrap().max_steps)
                    });
                endpoint_max_success[exact_out][usize::from(left)] += 1;
                let before_tick = p.raydium_clmm.as_ref().unwrap().tick_current;
                let after_state = max_result.next_pool.raydium_clmm.as_ref().unwrap();
                let distance = before_tick.abs_diff(after_state.tick_current);
                crossed[exact_out][usize::from(left)] += usize::from(distance >= 1);
                crossed_twice[exact_out][usize::from(left)] += usize::from(distance >= 2);
                let stopped = max_result
                    .next_pool
                    .raydium_clmm
                    .as_ref()
                    .unwrap()
                    .tick_arrays
                    .iter()
                    .flat_map(|a| a.ticks.iter())
                    .any(|t| {
                        max_result
                            .next_pool
                            .raydium_clmm
                            .as_ref()
                            .unwrap()
                            .sqrt_price_x64
                            == super::super::amount(super::super::price(true, t.tick))
                    });
                stopped_on_tick[exact_out][usize::from(left)] += usize::from(stopped);
                let over = compare_random_case(
                    &p,
                    &super::super::amount(max.saturating_add(1)),
                    left,
                    exact_in_mode,
                );
                assert!(over.is_none(), "max+1 unexpectedly succeeded");
                endpoint_over_rejected[exact_out][usize::from(left)] += 1;
                // Keep the maximum successful result alive for the
                // complete-state comparison while probing max-1 below.
                drop(max_result);
                let x = max.saturating_sub(1);
                super::super::amount(x.max(1))
            } else {
                let mut probe = p.clone();
                let edge = one_tick_maximum(&mut probe, left, exact_in_mode);
                super::super::amount(edge.saturating_mul(2).max(1))
            };
            if let Some(actual) = compare_random_case(&p, &n, left, exact_in_mode) {
                if kind == 1 {
                    endpoint_max_minus_one[exact_out][usize::from(left)] += 1;
                }
                counts[exact_out][usize::from(left)] += 1;
                let before_tick = p.raydium_clmm.as_ref().unwrap().tick_current;
                let after_tick = actual.next_pool.raydium_clmm.as_ref().unwrap().tick_current;
                let distance = before_tick.abs_diff(after_tick);
                crossed[exact_out][usize::from(left)] += usize::from(distance >= 1);
                crossed_twice[exact_out][usize::from(left)] += usize::from(distance >= 2);
                let is_proven_tick = actual
                    .next_pool
                    .raydium_clmm
                    .as_ref()
                    .unwrap()
                    .tick_arrays
                    .iter()
                    .flat_map(|a| a.ticks.iter())
                    .any(|t| {
                        actual
                            .next_pool
                            .raydium_clmm
                            .as_ref()
                            .unwrap()
                            .sqrt_price_x64
                            == super::super::amount(super::super::price(true, t.tick))
                    });
                stopped_on_tick[exact_out][usize::from(left)] += usize::from(is_proven_tick);
            }
        }
    }
    eprintln!("ray full-pool random cells={counts:?}");
    eprintln!("ray max probes={endpoint_max_success:?}");
    eprintln!(
        "ray max-1 probes={endpoint_max_minus_one:?} max+1 rejections={endpoint_over_rejected:?}"
    );
    eprintln!(
        "ray crossings>=1={crossed:?} >=2={crossed_twice:?} stopped_ticks={stopped_on_tick:?}"
    );
    assert!(counts.iter().flatten().all(|n| *n >= 200));
    assert!(endpoint_max_success.iter().flatten().all(|n| *n >= 30));
    assert!(endpoint_max_minus_one.iter().flatten().all(|n| *n >= 30));
    assert!(endpoint_over_rejected.iter().flatten().all(|n| *n >= 30));
    assert!(crossed.iter().flatten().all(|n| *n >= 50));
    assert!(crossed_twice.iter().flatten().all(|n| *n >= 30));
    assert!(stopped_on_tick.iter().flatten().all(|n| *n >= 10));
}

#[test]
fn ray_full_pool_random_dynamic_profile() {
    ray_full_pool_random_profile(0, "rayclmm-dynamic-quotes.json");
}

#[test]
fn ray_full_pool_random_token_fee_profile() {
    ray_full_pool_random_profile(1, "rayclmm-token-fee-quotes.json");
}

#[test]
fn ray_full_pool_random_bitmap_profile() {
    ray_full_pool_random_profile(2, "rayclmm-bitmap-quotes.json");
}

#[test]
fn ray_continuous_random_groups_preserve_full_state_across_time() {
    let fixtures = [
        "rayclmm-quotes.json",
        "rayclmm-dynamic-quotes.json",
        "rayclmm-token-fee-quotes.json",
        "rayclmm-bitmap-quotes.json",
        "rayclmm-seed-quotes.json",
    ];
    let mut rng = super::super::Rng(0x71d2_94a0_5f31);
    let mut groups = 0usize;
    let mut trades = 0usize;
    for file in fixtures {
        let base: Pool = serde_json::from_value(fixture(file)["base_pool"].clone()).unwrap();
        for _ in 0..20 {
            let mut pool = mutate_independent(&base, &mut rng);
            let count = 4 + rng.range(0, 2) as usize;
            for _ in 0..count {
                let state = pool.raydium_clmm.as_mut().unwrap();
                state.bank_slot += 1;
                state.bank_unix_timestamp += 1 + rng.range(0, 20);
                let left = rng.bit();
                let exact_in = rng.bit();
                let n = super::super::amount(rng.log(100_000, 500_000));
                let reference = super::quote(&pool, &n, left, exact_in)
                    .unwrap_or_else(|e| panic!("continuous reference rejected: {e}"));
                let actual = if exact_in {
                    xone_protocol_math::quote_exact_in(&pool, &n, left)
                } else {
                    exact_out::quote_exact_out(&pool, &n, left).map(|q| Swap {
                        amount_out: q.amount_out,
                        consumed_in: q.amount_in,
                        remaining_in: Amount::zero(),
                        next_pool: q.next_pool,
                    })
                }
                .unwrap_or_else(|e| panic!("continuous production rejected: {e}"));
                assert_eq!(reference.amount_out, actual.amount_out);
                assert_eq!(reference.consumed_in, actual.consumed_in);
                assert_eq!(reference.remaining_in, actual.remaining_in);
                assert_eq!(reference.next_pool, actual.next_pool);
                pool = actual.next_pool;
                trades += 1;
            }
            groups += 1;
        }
    }
    eprintln!("ray continuous groups={groups}, trades={trades}");
    assert_eq!(groups, 100);
    assert!(trades >= 400);
}

#[test]
fn ray_dynamic_filter_and_decay_boundaries_plus_minus_one_are_independent() {
    let base: Pool =
        serde_json::from_value(fixture("rayclmm-dynamic-quotes.json")["base_pool"].clone())
            .unwrap();
    let mut rng = super::super::Rng(0xb31a_47c2);
    let mut counts = [[0usize; 2]; 8];
    let mut modes = [0usize, 1usize];
    modes.swap(0, rng.range(0, 1) as usize);
    for mode in modes {
        for (cell, boundary) in [0u8, 1, 2, 3, 4, 5].into_iter().enumerate() {
            while counts[cell][mode] < 30 {
                let mut p = mutate_independent(&base, &mut rng);
                let state = p.raydium_clmm.as_mut().unwrap();
                let anchor = base.raydium_clmm.as_ref().unwrap().bank_unix_timestamp;
                let d = state.dynamic_fee.as_mut().unwrap();
                d.filter_period = rng.range(2, 200) as u32;
                d.decay_period = d.filter_period + rng.range(1, 200) as u32;
                let delta = match boundary {
                    0 => u64::from(d.filter_period.saturating_sub(1)),
                    1 => u64::from(d.filter_period),
                    2 => u64::from(d.filter_period + 1),
                    3 => u64::from(d.decay_period.saturating_sub(1)),
                    4 => u64::from(d.decay_period),
                    _ => u64::from(d.decay_period + 1),
                };
                state.bank_unix_timestamp = anchor + delta;
                d.last_update_timestamp = anchor;
                let input = super::super::amount(rng.log(100_000, 1_000_000));
                compare_random_case(&p, &input, rng.bit(), mode == 0)
                    .unwrap_or_else(|| panic!("dynamic boundary rejected mode={mode} cell={cell}"));
                counts[cell][mode] += 1;
            }
        }
        for cell in 6..8 {
            while counts[cell][mode] < 30 {
                let mut p = mutate_independent(&base, &mut rng);
                let state = p.raydium_clmm.as_mut().unwrap();
                let d = state.dynamic_fee.as_mut().unwrap();
                d.volatility_accumulator = d.max_volatility_accumulator;
                d.volatility_reference = d.max_volatility_accumulator;
                let now = state.bank_unix_timestamp;
                d.last_update_timestamp = now;
                let input = super::super::amount(rng.log(100_000, 1_000_000));
                compare_random_case(&p, &input, rng.bit(), mode == 0)
                    .unwrap_or_else(|| panic!("dynamic cap rejected mode={mode} cell={cell}"));
                counts[cell][mode] += 1;
            }
        }
    }
    eprintln!("ray dynamic boundary cells={counts:?}");
    assert!(counts.iter().all(|n| n.iter().all(|v| *v >= 30)));
}

#[test]
fn ray_random_single_field_rejections_match_error_codes() {
    let base: Pool =
        serde_json::from_value(fixture("rayclmm-quotes.json")["base_pool"].clone()).unwrap();
    let mut rng = super::super::Rng(0x9e11_3c07);
    let mut counts = [0usize; 3];
    for i in 0..10 {
        let p = mutate_independent(&base, &mut rng);
        let actual =
            xone_protocol_math::quote_exact_in(&p, &super::super::amount(0u64), i % 2 == 0);
        match (
            super::quote(&p, &super::super::amount(0u64), i % 2 == 0, true),
            actual,
        ) {
            (Err(expected), Err(got)) => {
                assert_eq!(expected, got);
                assert_eq!(got.0, "ZERO_INPUT");
                counts[0] += 1;
            }
            (expected, got) => panic!("zero-input one-sided rejection {expected:?} / {got:?}"),
        }
    }
    for i in 0..10 {
        let p = mutate_independent(&base, &mut rng);
        let n = super::super::amount(0u64);
        let actual = exact_out::quote_exact_out(&p, &n, i % 2 == 0);
        match (super::quote(&p, &n, i % 2 == 0, false), actual) {
            (Err(expected), Err(got)) => {
                assert_eq!(expected, got);
                assert_eq!(got.0, "EXACT_OUT_ZERO_OUTPUT");
                counts[1] += 1;
            }
            (expected, got) => panic!("zero-output one-sided rejection {expected:?} / {got:?}"),
        }
    }
    for i in 0..10 {
        let mut p = mutate_independent(&base, &mut rng);
        p.raydium_clmm.as_mut().unwrap().max_steps = 0;
        let n = super::super::amount(rng.log(1, 1_000_000));
        let actual = xone_protocol_math::quote_exact_in(&p, &n, i % 2 == 0);
        match (super::quote(&p, &n, i % 2 == 0, true), actual) {
            (Err(expected), Err(got)) => {
                assert_eq!(expected, got);
                assert_eq!(got.0, "RAYCLMM_STATE_PARAMETERS");
                counts[2] += 1;
            }
            (expected, got) => panic!("invalid-state one-sided rejection {expected:?} / {got:?}"),
        }
    }
    eprintln!("Ray random single-field rejection counts [zero-in/zero-out/state]={counts:?}");
    assert!(counts.iter().all(|n| *n >= 10));
}

/// Replays all classic Raydium quote corpora. A single root test calls this
/// once, avoiding duplicated 40 MB JSON parses across profiles.
pub(super) fn run_pinned() {
    replay("rayclmm-quotes.json", 480, true);
    replay("rayclmm-token-fee-quotes.json", 968, true);
    replay("rayclmm-dynamic-quotes.json", 348, true);
    replay("rayclmm-bitmap-quotes.json", 364, true);
    replay("rayclmm-seed-quotes.json", 464, true);
}

#[test]
fn pinned_ray_exact_out_matches_independent_model_and_complete_state() {
    let f = fixture("rayclmm-exact-out.json");
    let cases = f["cases"].as_array().unwrap();
    assert!(cases.len() >= 1200);
    let mut success = 0usize;
    for c in cases {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let n: Amount = c["target"].as_str().unwrap().parse().unwrap();
        let left = c["zeroForOne"].as_bool().unwrap();
        let actual = exact_out::quote_exact_out(&p, &n, left);
        let reference = super::quote(&p, &n, left, false);
        match (c["passed"].as_bool().unwrap(), actual, reference) {
            (true, Ok(a), Ok(r)) => {
                assert_eq!(a.amount_out, r.amount_out);
                assert_eq!(a.amount_in, r.consumed_in);
                assert_eq!(a.next_pool, r.next_pool);
                assert_eq!(a.amount_in.to_string(), c["requiredInput"]);
                success += 1;
            }
            (false, Err(a), Err(r)) => assert_eq!(a, r, "exact-out rejection"),
            (passed, a, r) => {
                panic!("exact-out mismatch passed={passed} actual={a:?} reference={r:?}")
            }
        }
    }
    assert!(success >= 800);
}

#[test]
fn pinned_ray_profiles_match_complete_post_pool() {
    run_pinned();
}
