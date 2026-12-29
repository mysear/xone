use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde_json::Value;
use xone_protocol_math::balancer_multi;
fn values(v: &Value) -> Vec<BigUint> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|x| x.as_str().unwrap().parse().unwrap())
        .collect()
}
fn amount(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}
#[test]
fn original_multi_weighted_callbacks_match_outputs_reverts_and_entire_poststate() {
    let data: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/balancer-multi-quotes.json"
    ))
    .unwrap();
    assert_eq!(
        data["reference"]["revision"],
        "e281ff40583c39bf1d46c322334b2b13936e0e33"
    );
    let (mut positive, mut rejected) = (0, 0);
    for (id, c) in data["cases"].as_array().unwrap().iter().enumerate() {
        let got = balancer_multi::quote_exact_in(
            &values(&c["balances"]),
            &values(&c["weights"]),
            &values(&c["scales"]),
            &amount(&c["fee"]),
            &amount(&c["input"]),
            c["index_in"].as_u64().unwrap() as usize,
            c["index_out"].as_u64().unwrap() as usize,
        );
        let e = &c["expected"];
        if e["reverted"] == true || e["amount_out"] == "0" {
            assert!(got.is_err(), "case {id} {c}");
            rejected += 1;
        } else {
            let q = got.unwrap_or_else(|e| panic!("case {id}: {e}: {c}"));
            assert_eq!(q.amount_out, amount(&e["amount_out"]), "case {id}");
            assert_eq!(q.next_balances, values(&e["next_balances"]), "case {id}");
            positive += 1;
        }
    }
    assert!(positive > 200 && rejected > 100, "{positive}/{rejected}");
    for s in data["sequences"].as_array().unwrap() {
        let mut b = values(&s["balances"]);
        for step in s["steps"].as_array().unwrap() {
            let q = balancer_multi::quote_exact_in(
                &b,
                &values(&s["weights"]),
                &values(&s["scales"]),
                &amount(&s["fee"]),
                &amount(&step["input"]),
                step["index_in"].as_u64().unwrap() as usize,
                step["index_out"].as_u64().unwrap() as usize,
            )
            .unwrap();
            assert_eq!(q.amount_out, amount(&step["expected"]["amount_out"]));
            assert_eq!(q.next_balances, values(&step["expected"]["next_balances"]));
            b = q.next_balances;
        }
    }
}

// A small independent GIVEN_OUT/GIVEN_IN model for equal-weight weighted pools.
// Equal weights keep the exponent exactly one, so this exercises the multi-asset
// dispatch and all ordered pairs without importing the production implementation
// or relying on an ExactIn-derived target.
const ONE: u64 = 1_000_000_000_000_000_000;

fn ceil(a: &BigUint, b: &BigUint) -> BigUint {
    if a.is_zero() {
        BigUint::zero()
    } else {
        (a - 1u8) / b + 1u8
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WeightedMultiRef {
    input: BigUint,
    output: BigUint,
    next: Vec<BigUint>,
}

fn weighted_multi_exact_out_ref(
    balances: &[BigUint],
    scales: &[BigUint],
    fee: &BigUint,
    target: &BigUint,
    i: usize,
    j: usize,
) -> Result<WeightedMultiRef, &'static str> {
    if i >= balances.len() || j >= balances.len() || i == j || balances.len() != scales.len() {
        return Err("BALANCER_MULTI_INDEX");
    }
    let xi = &balances[i] * &scales[i] / BigUint::from(ONE);
    let xj = &balances[j] * &scales[j] / BigUint::from(ONE);
    let amount = target * &scales[j] / BigUint::from(ONE);
    if amount > &xj * 3u8 / 10u8 {
        return Err("BALANCER_MULTI_MAX_OUT_RATIO");
    }
    if amount >= xj {
        return Err("INSUFFICIENT_LIQUIDITY");
    }
    // Equal weights make weightOut / weightIn == 1.  This is the exact
    // weighted invariant base and avoids any transcendental approximation.
    let base = ceil(&(&xj * ONE), &(&xj - &amount));
    let excess = if base >= BigUint::from(ONE) {
        &base - ONE
    } else {
        BigUint::zero()
    };
    let net = ceil(&(&xi * excess), &scales[i]);
    let gross = ceil(&(&net * ONE), &(BigUint::from(ONE) - fee));
    let mut next = balances.to_vec();
    next[i] += &gross;
    next[j] -= target;
    Ok(WeightedMultiRef {
        input: gross,
        output: target.clone(),
        next,
    })
}

fn weighted_multi_exact_in_ref(
    balances: &[BigUint],
    scales: &[BigUint],
    fee: &BigUint,
    input: &BigUint,
    i: usize,
    j: usize,
) -> Result<WeightedMultiRef, &'static str> {
    if i >= balances.len() || j >= balances.len() || i == j || balances.len() != scales.len() {
        return Err("BALANCER_MULTI_INDEX");
    }
    let xi = &balances[i] * &scales[i] / BigUint::from(ONE);
    let xj = &balances[j] * &scales[j] / BigUint::from(ONE);
    let net = input - ceil(&(input * fee), &BigUint::from(ONE));
    let amount = &net * &scales[i] / BigUint::from(ONE);
    if amount > &xi * 3u8 / 10u8 {
        return Err("BALANCER_MULTI_MAX_IN_RATIO");
    }
    let base = ceil(&(&xi * ONE), &(&xi + &amount));
    let complement = if base >= BigUint::from(ONE) {
        BigUint::zero()
    } else {
        BigUint::from(ONE) - base
    };
    let out_scaled = &xj * complement / BigUint::from(ONE);
    let output = &out_scaled * ONE / &scales[j];
    if output.is_zero() {
        return Err("INSUFFICIENT_OUTPUT");
    }
    let mut next = balances.to_vec();
    next[i] += input;
    next[j] -= &output;
    Ok(WeightedMultiRef {
        input: input.clone(),
        output,
        next,
    })
}

struct MultiRng(u64);
impl MultiRng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }
}

fn multi_log_target(max: &BigUint, rng: &mut MultiRng) -> BigUint {
    let bits = max.bits().max(1) as usize;
    let exponent = (rng.next() as usize) % bits;
    let base = BigUint::one() << exponent;
    if base >= *max {
        return max.clone();
    }
    base.clone() + BigUint::from(rng.next()) % (max - &base + 1u8)
}

#[test]
fn weighted_multi_arbitrary_exact_out_targets_cover_all_ordered_pairs() {
    let mut rng = MultiRng(0x7eed_2026_1229_0042);
    let fee = BigUint::from(1_000_000_000_000u64);
    let mut successes = 0usize;
    let mut rejected = 0usize;
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/multi-asset-state.json"
    ))
    .unwrap();
    let base: xone_domain::Pool =
        serde_json::from_value(fixture["pools"].as_array().unwrap()[0].clone()).unwrap();
    for state in 0..40 {
        let mut balances = Vec::with_capacity(4);
        let mut scales = Vec::with_capacity(4);
        for _ in 0..4 {
            let decimals = [6u32, 8, 18][(rng.next() % 3) as usize];
            let scale = BigUint::from(10u8).pow(36 - decimals);
            let reserve =
                BigUint::from(10u8).pow(decimals) * (1_000_000u64 + rng.next() % 90_000_000);
            balances.push(reserve);
            scales.push(scale);
        }
        let weights = vec![BigUint::from(ONE / 4); 4];
        assert_eq!(weights.iter().sum::<BigUint>(), BigUint::from(ONE));
        let mut pool = base.clone();
        {
            let state = pool.multi_asset.as_mut().unwrap();
            state.assets.clear();
            for (k, (balance, scale)) in balances.iter().zip(&scales).enumerate() {
                state.assets.push(xone_domain::multi_asset::MultiAsset {
                    token: format!("0x{:040x}", k + 1),
                    balance: xone_domain::Amount(balance.clone()),
                    scaling: xone_domain::Amount(scale.clone()),
                    code_sha256: "d".repeat(64),
                });
            }
            state.weights = weights.iter().cloned().map(xone_domain::Amount).collect();
        }
        pool.token0 = pool.multi_asset.as_ref().unwrap().assets[0].token.clone();
        pool.token1 = pool.multi_asset.as_ref().unwrap().assets[1].token.clone();
        pool.reserve0 = xone_domain::Amount(balances[0].clone());
        pool.reserve1 = xone_domain::Amount(balances[1].clone());
        pool.fee_numerator = fee.to_u64_digits().first().copied().unwrap();
        pool.fee_denominator = ONE;
        pool.validate()
            .unwrap_or_else(|e| panic!("state {state} invalid: {e}"));
        for i in 0..4 {
            for j in 0..4 {
                if i == j {
                    continue;
                }
                let maximum = &balances[j] * 3u8 / 10u8;
                assert!(maximum > BigUint::from(2u8));
                let targets = [
                    BigUint::one(),
                    BigUint::from(2u8),
                    multi_log_target(&maximum, &mut rng),
                    maximum.clone(),
                    &maximum + 1u8,
                ];
                for target in targets {
                    let expected =
                        weighted_multi_exact_out_ref(&balances, &scales, &fee, &target, i, j);
                    let tokens = &pool.multi_asset.as_ref().unwrap().assets;
                    let actual = xone_protocol_math::multi_asset::quote_exact_out_tokens(
                        &pool,
                        &xone_domain::Amount(target.clone()),
                        &tokens[i].token,
                        &tokens[j].token,
                    );
                    match (expected, actual) {
                        (Ok(reference), Ok(production)) => {
                            assert_eq!(
                                production.consumed_in.0, reference.input,
                                "state {state} {i}->{j}"
                            );
                            assert_eq!(production.amount_out.0, reference.output);
                            assert_eq!(production.next_pool, {
                                let mut expected_pool = pool.clone();
                                let (reserve0, reserve1) = {
                                    let s = expected_pool.multi_asset.as_mut().unwrap();
                                    s.assets[i].balance.0 += &reference.input;
                                    s.assets[j].balance.0 -= &reference.output;
                                    (s.assets[0].balance.clone(), s.assets[1].balance.clone())
                                };
                                expected_pool.reserve0 = reserve0;
                                expected_pool.reserve1 = reserve1;
                                expected_pool
                            });
                            let replay = xone_protocol_math::multi_asset::quote_exact_in_tokens(
                                &pool,
                                &xone_domain::Amount(reference.input.clone()),
                                &tokens[i].token,
                                &tokens[j].token,
                            );
                            let replay_ref = weighted_multi_exact_in_ref(
                                &balances,
                                &scales,
                                &fee,
                                &reference.input,
                                i,
                                j,
                            );
                            match (replay_ref, replay) {
                                (Ok(replay_ref), Ok(replay)) => {
                                    assert_eq!(replay.amount_out.0, replay_ref.output);
                                    assert_eq!(replay.next_pool, {
                                        let mut expected_pool = pool.clone();
                                        let (reserve0, reserve1) = {
                                            let s = expected_pool.multi_asset.as_mut().unwrap();
                                            s.assets[i].balance.0 += &reference.input;
                                            s.assets[j].balance.0 -= &replay_ref.output;
                                            (
                                                s.assets[0].balance.clone(),
                                                s.assets[1].balance.clone(),
                                            )
                                        };
                                        expected_pool.reserve0 = reserve0;
                                        expected_pool.reserve1 = reserve1;
                                        expected_pool
                                    });
                                }
                                (Err(reference), Err(production)) => {
                                    assert_eq!(production.0, reference);
                                }
                                (reference, production) => {
                                    panic!("weighted-multi ExactIn replay mismatch state={state} pair={i}->{j} ref={reference:?} prod={production:?}")
                                }
                            }
                            successes += 1;
                        }
                        (Err(reference), Err(production)) => {
                            assert_eq!(production.0, reference, "state {state} {i}->{j}");
                            rejected += 1;
                        }
                        (reference, production) => {
                            panic!("weighted-multi mismatch state={state} pair={i}->{j} target={target} ref={reference:?} prod={production:?}")
                        }
                    }
                }
            }
        }
    }
    assert!(successes >= 40 * 12 * 4, "successes={successes}");
    assert!(rejected >= 40 * 12, "rejected={rejected}");
}
