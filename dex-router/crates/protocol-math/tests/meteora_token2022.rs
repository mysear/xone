use num_traits::ToPrimitive;
use serde_json::Value;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{quote_exact_in, quote_exact_out};


fn token2022_inner_exact_in_delivery_with_base(
    pool: &Pool,
    base: &Pool,
    gross_input: &Amount,
    zero: bool,
) -> Result<u64, xone_domain::Error> {
    let token = pool
        .meteora
        .as_ref()
        .and_then(|state| state.token2022.as_ref())
        .ok_or_else(|| xone_domain::err("METEORA_TOKEN2022_STATE"))?;
    let gross = gross_input
        .0
        .to_u64()
        .ok_or_else(|| xone_domain::err("METEORA_U64_INPUT"))?;
    let inner = if zero {
        gross
            .checked_sub(token.fee(gross)?)
            .filter(|value| *value > 0)
            .ok_or_else(|| xone_domain::err("METEORA_TOKEN2022_INSUFFICIENT_INPUT"))?
    } else {
        gross
    };
    let quote = xone_protocol_math::meteora::quote_exact_in(&base, &Amount(inner.into()), zero)?;
    let output = quote
        .amount_out
        .0
        .to_u64()
        .ok_or_else(|| xone_domain::err("METEORA_U64_OUTPUT"))?;
    if zero {
        Ok(output)
    } else {
        output
            .checked_sub(token.fee(output)?)
            .ok_or_else(|| xone_domain::err("METEORA_TOKEN2022_RECIPIENT_CREDIT"))
    }
}

fn token2022_active_capacity(pool: &Pool, zero: bool) -> u64 {
    let state = pool.meteora.as_ref().unwrap();
    let pair = state.pair().unwrap();
    let active = i32::from_le_bytes(pair[76..80].try_into().unwrap());
    let array_index = i64::from(active.div_euclid(70));
    let array = state
        .bin_arrays
        .iter()
        .find(|array| array.index == array_index)
        .unwrap();
    let raw = hex::decode(&array.data).unwrap();
    let offset = 56 + active.rem_euclid(70) as usize * 144;
    let start = offset + if zero { 8 } else { 0 };
    let gross = u64::from_le_bytes(raw[start..start + 8].try_into().unwrap());
    if zero {
        gross
    } else {
        let token = state.token2022.as_ref().unwrap();
        gross - token.fee(gross).unwrap()
    }
}

fn token2022_log_target(maximum: u64, seed: &mut u64) -> u64 {
    *seed = (*seed).wrapping_add(0x9e3779b97f4a7c15);
    let mut x = *seed;
    x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
    let x = x ^ (x >> 31);
    let bits = 64 - maximum.leading_zeros();
    let exponent = (x % u64::from(bits.max(1))) as u32;
    let base = 1u64.checked_shl(exponent).unwrap_or(maximum);
    if base >= maximum {
        maximum
    } else {
        *seed = (*seed).wrapping_add(0x9e3779b97f4a7c15);
        base + (*seed % (maximum - base + 1))
    }
}
#[test]
fn token2022_epoch_transfer_fee_cap_withheld_and_exact_output_match_original() {
    let f: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/meteora-token2022.json"
        ))
        .unwrap(),
    )
    .unwrap();
    let (mut full, mut reject) = (0, 0);
    for c in f["cases"].as_array().unwrap() {
        let mut previous: Option<Pool> = None;
        for s in c["steps"].as_array().unwrap() {
            let p: Pool = serde_json::from_value(s["pool"].clone()).unwrap();
            p.validate()
                .unwrap_or_else(|e| panic!("case {} validate {e}", c["index"]));
            if let Some(mut prior) = previous.take() {
                prior.meteora.as_mut().unwrap().derived = false;
                assert_eq!(prior, p);
            }
            let amount: Amount = s["amount"].as_str().unwrap().parse().unwrap();
            let zero = c["zero_for_one"].as_bool().unwrap();
            let q = if c["exact_out"] == true {
                xone_protocol_math::exact_out::quote_exact_out(&p, &amount, zero)
                    .map(|q| (q.amount_in, q.amount_out, q.next_pool))
            } else {
                xone_protocol_math::quote_exact_in(&p, &amount, zero)
                    .map(|q| (q.consumed_in, q.amount_out, q.next_pool))
            };
            if s["passed"] == false {
                assert!(q.is_err(), "case {} accepted", c["index"]);
                reject += 1;
                continue;
            }
            let (input, output, next) = q.unwrap_or_else(|e| panic!("case {} {e}", c["index"]));
            assert_eq!(input.to_string(), s["actual_input"].as_str().unwrap());
            assert_eq!(output.to_string(), s["actual_output"].as_str().unwrap());
            let mut after: Pool = serde_json::from_value(s["after"].clone()).unwrap();
            after.meteora.as_mut().unwrap().derived = true;
            assert_eq!(next, after, "case {} complete Token2022 state", c["index"]);
            previous = Some(next);
            full += 1;
        }
    }
    assert_eq!(full, 128);
    assert_eq!(reject, 40);
}


#[test]
fn token2022_arbitrary_exact_out_targets_cover_gross_and_net_transfer_fee_rounding() {
    let f: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/meteora-token2022.json"
        ))
        .unwrap(),
    )
    .unwrap();

    let mut fixtures = [Vec::<Pool>::new(), Vec::<Pool>::new()];
    for case in f["cases"].as_array().unwrap() {
        if case["exact_out"] != true {
            continue;
        }
        let direction = usize::from(!case["zero_for_one"].as_bool().unwrap());
        for step in case["steps"].as_array().unwrap() {
            if step["passed"] == true {
                let pool: Pool = serde_json::from_value(step["pool"].clone()).unwrap();
                pool.validate().unwrap();
                fixtures[direction].push(pool);
            }
        }
    }
    let mut successes = [0usize; 2];
    let mut rejected = [0usize; 2];
    let mut seed = 0x7e20_2026_1229_u64;
    for direction in 0..2 {
        assert!(!fixtures[direction].is_empty());
        for state_index in 0..40usize {
            let mut pool = fixtures[direction][state_index % fixtures[direction].len()].clone();
            let token = pool.meteora.as_mut().unwrap().token2022.as_mut().unwrap();
            let mut mint = hex::decode(&token.mint_data).unwrap();
            let basis_points = 1u16 + ((state_index * 997 + direction * 313) % 9_998) as u16;
            let maximum_fee =
                1u64 + (state_index as u64 * 1_000_003 + 17 * direction as u64) % 1_000_000;
            for offset in [250usize, 268usize] {
                mint[offset..offset + 8].copy_from_slice(&maximum_fee.to_le_bytes());
                mint[offset + 8..offset + 10].copy_from_slice(&basis_points.to_le_bytes());
            }
            token.mint_data = hex::encode(mint);
            // Keep this arbitrary-target corpus on the active initialized bin.
            // The fixture's valid active bin has ample capacity for all five
            // direct targets, and bounding traversal keeps the test under the
            // per-file runtime budget.
            pool.meteora.as_mut().unwrap().max_steps = 1;
            pool.validate().unwrap_or_else(|error| {
                panic!("mutated Token2022 state invalid direction={direction} state={state_index}: {error}")
            });
            let zero = direction == 0;
            let maximum = token2022_active_capacity(&pool, zero);
            assert!(maximum > 2, "active Token2022 bin has no capacity");
            let targets = [
                1u64,
                2,
                token2022_log_target(maximum, &mut seed),
                maximum,
                maximum.saturating_add(1),
            ];
            let mut base = pool.clone();
            base.protocol = xone_domain::meteora::PROFILE.into();
            base.adapter_version = xone_domain::meteora::ADAPTER.into();
            let state = base.meteora.as_mut().unwrap();
            state.token2022 = None;
            let mut pair = state.pair().unwrap();
            pair[880] = 0;
            state.pair_data = hex::encode(pair);

            for (target_index, target) in targets.into_iter().enumerate() {
                let target = Amount(target.into());
                let quote = xone_protocol_math::exact_out::quote_exact_out(&pool, &target, zero);
                let quote = match (target.0.to_u64().unwrap() > maximum, quote) {
                    (true, Err(error)) => {
                        assert!(
                            matches!(
                                error.0.as_str(),
                                "METEORA_LIQUIDITY_EXHAUSTED"
                                    | "METEORA_STEP_BUDGET"
                                    | "METEORA_INSUFFICIENT_OUTPUT"
                            ),
                            "unexpected Token2022 capacity error {}",
                            error.0
                        );
                        rejected[direction] += 1;
                        continue;
                    }
                    (true, Ok(quote)) => panic!(
                        "Token2022 max+1 accepted direction={direction} state={state_index} target={target} quote={quote:?}"
                    ),
                    (false, Ok(quote)) => quote,
                    (false, Err(error)) => panic!(
                        "Token2022 reachable arbitrary target rejected direction={direction} state={state_index} target_index={target_index} target={target}: {error}"
                    ),
                };
                assert_eq!(quote.amount_out, target);
                // Full Pool::validate is performed for each generated input
                // state. The quote path mutates only pair bytes, so parsing
                // those bytes here checks the post-state shape without
                // re-running the expensive fixture-wide validator per target.
                let post = quote.next_pool.meteora.as_ref().unwrap();
                assert_eq!(post.pair_data.len(), 1_808);
                let replay = token2022_inner_exact_in_delivery_with_base(
                    &pool,
                    &base,
                    &quote.amount_in,
                    zero,
                )
                    .unwrap_or_else(|error| {
                        panic!(
                            "Token2022 ExactIn replay rejected direction={direction} state={state_index} target={target}: {error}"
                        )
                    });
                assert!(replay >= target.0.to_u64().unwrap());
                if quote.amount_in.0 > 1u8.into() {
                    match token2022_inner_exact_in_delivery_with_base(
                        &pool,
                        &base,
                        &Amount((&quote.amount_in.0 - 1u8).into()),
                        zero,
                    ) {
                        Ok(previous) => assert!(previous < target.0.to_u64().unwrap()),
                        Err(error) => assert!(
                            matches!(
                                error.0.as_str(),
                                "METEORA_TOKEN2022_INSUFFICIENT_INPUT"
                                    | "METEORA_INSUFFICIENT_OUTPUT"
                                    | "METEORA_TOKEN2022_RECIPIENT_CREDIT"
                                    | "METEORA_U64_INPUT"
                                    | "METEORA_LIQUIDITY_EXHAUSTED"
                            ),
                            "unexpected Token2022 x-1 error {}",
                            error.0
                        ),
                    }
                }
                successes[direction] += 1;
            }
        }
        assert!(successes[direction] >= 150);
        eprintln!(
            "Token2022 direction={} success={} rejected={} states=40 targets/state=5",
            direction, successes[direction], rejected[direction]
        );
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

#[test]
fn fixed_seed_random_token2022_targets_both_directions() {
    let fixture: Value = serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/meteora-token2022.json"
        ))
        .unwrap(),
    )
    .unwrap();

    let mut pools: [Vec<(Pool, Amount)>; 2] = std::array::from_fn(|_| Vec::new());
    for case in fixture["cases"].as_array().unwrap() {
        if case["exact_out"] != true {
            continue;
        }
        let zero = case["zero_for_one"].as_bool().unwrap();
        for step in case["steps"].as_array().unwrap() {
            if step["passed"] == true {
                pools[usize::from(!zero)].push((
                    serde_json::from_value(step["pool"].clone()).unwrap(),
                    step["amount"].as_str().unwrap().parse().unwrap(),
                ));
            }
        }
    }
    let mut rng = Rng(0x544f4b454e323032);
    for (direction, candidates) in pools.iter().enumerate() {
        assert!(
            !candidates.is_empty(),
            "missing Token-2022 direction {direction}"
        );
        let zero = direction == 0;
        for sample in 0..200 {
            let (pool, target) = &candidates[(rng.next() as usize) % candidates.len()];
            let quote = quote_exact_out(pool, target, zero).unwrap_or_else(|error| {
                panic!("Token-2022 direction {direction} sample {sample}: {error}")
            });
            assert_eq!(quote.amount_out, *target);
            assert!(quote.amount_in > Amount::zero());
            let previous = Amount((&quote.amount_in.0 - 1u8).into());
            assert!(
                quote_exact_in(pool, &previous, zero).map_or(true, |q| q.amount_out < *target),
                "Token-2022 direction {direction} sample {sample} x-1 reaches target"
            );
        }
    }
}
