//! ManagedPool.sol, CircuitBreakerStorageLib.sol and CircuitBreakerLib.sol
//! pinned by managed-v2-breaker.json. See also validateCircuitMath in
//! integration/tools/reference/balancer-managed-v2-breaker/checker.cjs.
//! As in managed_v2_random_differential.rs, cached ratios and percentages
//! are two independently quantized representations of the original bounds.

use super::*;
use xone_domain::managed_v2_circuit_state::{
    ManagedV2CircuitState, ManagedV2CircuitToken, ADAPTER_VERSION, PROTOCOL,
};

const TRIP: &str = "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED";
const WIDTH: &str = "MANAGED_V2_CIRCUIT_UINT256";
const EMPTY: &str = "MANAGED_V2_CIRCUIT_ZERO_DIVISION";
const STALE: &str = "MANAGED_V2_CIRCUIT_CURRENT_GETTER";

fn ratio(word: &BigUint, weight: &BigUint, lower: bool) -> Result<BigUint, String> {
    let pct = field(word, if lower { 0 } else { 16 }, 16) << 48usize;
    if pct.is_zero() {
        return Ok(BigUint::zero());
    }
    if field(word, 32, 64) == *weight {
        let cached = field(word, if lower { 192 } else { 224 }, 32);
        return Ok(cached * 10u8 * ONE / u32::MAX);
    }
    let power = if lower { pow_up } else { pow_down };
    power(&pct, &(BigUint::from(ONE) - weight)).map_err(|e| e.0)
}

fn bound(word: &BigUint, weight: &BigUint, lower: bool) -> Result<BigUint, String> {
    let product = field(word, 96, 96) * ratio(word, weight, lower)?;
    Ok(if lower {
        up(&product, &BigUint::from(ONE))
    } else {
        product / ONE
    })
}

fn view(
    token: &str,
    word: &BigUint,
    weight: &BigUint,
    scale: &BigUint,
) -> Result<ManagedV2CircuitToken, String> {
    Ok(ManagedV2CircuitToken {
        token: token.to_owned(),
        state_word: Amount(word.clone()),
        reference_bpt_price: Amount(md(&field(word, 96, 96), scale)),
        reference_weight: Amount(field(word, 32, 64)),
        lower_percentage: Amount(field(word, 0, 16) << 48usize),
        upper_percentage: Amount(field(word, 16, 16) << 48usize),
        lower_bpt_price_bound: Amount(md(&bound(word, weight, true)?, scale)),
        upper_bpt_price_bound: Amount(md(&bound(word, weight, false)?, scale)),
    })
}

fn getters(p: &Pool) -> Result<ManagedV2CircuitState, String> {
    let s = p.multi_asset.as_ref().unwrap();
    let c = state(p).circuit_breakers.as_ref().unwrap();
    let tokens = c
        .tokens
        .iter()
        .enumerate()
        .map(|(i, t)| {
            let asset = &s.assets[i];
            view(
                &asset.token,
                &t.state_word.0,
                &s.weights[i].0,
                &asset.scaling.0,
            )
        })
        .collect::<Result<_, _>>()?;
    Ok(ManagedV2CircuitState { tokens })
}

pub(super) fn refresh(p: &mut Pool) -> Result<(), String> {
    if state(p).circuit_breakers.is_some() {
        state_mut(p).circuit_breakers = Some(getters(p)?);
    }
    Ok(())
}

pub(super) fn verify(p: &Pool) -> Result<(), String> {
    if let Some(c) = &state(p).circuit_breakers {
        if *c != getters(p)? {
            return Err(STALE.into());
        }
    }
    Ok(())
}

pub(super) fn install(p: &mut Pool, index: usize, word: BigUint) {
    p.protocol = PROTOCOL.into();
    p.adapter_version = ADAPTER_VERSION.into();
    let s = p.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    let c = m
        .circuit_breakers
        .get_or_insert_with(|| ManagedV2CircuitState {
            tokens: s
                .assets
                .iter()
                .zip(&s.weights)
                .map(|(a, w)| view(&a.token, &BigUint::zero(), &w.0, &a.scaling.0).unwrap())
                .collect(),
        });
    m.token_info[index].circuit_breaker_enabled = !word.is_zero();
    c.tokens[index].state_word = Amount(word);
    refresh(p).unwrap();
}

// For integer limits, floor(n/d) >= L iff n >= L*d and ceil(n/d) <= U
// iff n <= U*d. Cross products here are mathematical integers. Only the
// contract's n = supply * weight must fit in uint256.
fn side(
    p: &Pool,
    i: usize,
    supply: &BigUint,
    balance: &BigUint,
    lower: bool,
) -> Result<(), String> {
    let s = p.multi_asset.as_ref().unwrap();
    let c = state(p).circuit_breakers.as_ref().unwrap();
    let w = &s.weights[i].0;
    let limit = bound(&c.tokens[i].state_word.0, w, lower)?;
    if limit.is_zero() {
        return Ok(());
    }
    let n = supply * w;
    if n.bits() > 256 {
        return Err(WIDTH.into());
    }
    if balance.is_zero() {
        return Err(EMPTY.into());
    }
    let edge = limit * balance;
    if (lower && n < edge) || (!lower && n > edge) {
        return Err(TRIP.into());
    }
    Ok(())
}

fn balance(p: &Pool, i: usize) -> BigUint {
    let a = &p.multi_asset.as_ref().unwrap().assets[i];
    md(&a.balance.0, &a.scaling.0)
}

pub(super) fn check_regular(
    p: &Pool,
    i: usize,
    j: usize,
    gross: &BigUint,
    out: &BigUint,
) -> Result<(), String> {
    let m = state(p);
    if m.circuit_breakers.is_none() {
        return Ok(());
    }
    side(p, i, &m.actual_supply.0, &(balance(p, i) + gross), true)?;
    side(p, j, &m.actual_supply.0, &(balance(p, j) - out), false)
}

pub(super) fn check(p: &Pool, i: usize, join: bool, q: &Quote) -> Result<(), String> {
    let m = state(p);
    if m.circuit_breakers.is_none() {
        return Ok(());
    }
    let supply = &m.actual_supply.0;
    let after = if join {
        supply + &q.output
    } else {
        supply - &q.input
    };
    if after.bits() > 256 {
        return Err(WIDTH.into());
    }
    for k in 0..m.token_info.len() {
        let mut b = balance(p, k);
        if k == i {
            if join {
                b += &q.scaled;
            } else {
                b -= &q.scaled;
            }
        }
        side(p, k, &after, &b, true)?;
        side(p, k, &after, &b, false)?;
    }
    Ok(())
}

#[test]
fn fixture_breaker_original_words_getters_clocks_and_complete_swaps() {
    let raw = fixture("managed-v2-breaker.json");
    let pools = fixture("managed-v2-breaker-pools.json");
    assert_eq!(
        raw["authority"],
        "independent-local-original-managed-v2-breaker"
    );
    assert!(raw["cases"] == pools["cases"]);
    let banks = pools["banks"].as_array().unwrap();
    assert_eq!(banks.len(), 300);
    assert_eq!(banks.len(), raw["banks"].as_array().unwrap().len());
    let (mut views, mut ratios, mut clocks) = (0, 0, 0);
    for (k, bank) in banks.iter().enumerate() {
        let source = &raw["banks"][k];
        assert_eq!(source["id"], bank["id"]);
        let checkpoint = raw["checkpoints"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["bank"] == bank["id"]);
        for (j, row) in bank["pools"].as_array().unwrap().iter().enumerate() {
            let p: Pool = serde_json::from_value(row["pool"].clone()).unwrap();
            let s = p.multi_asset.as_ref().unwrap();
            let m = state(&p);
            let original = &source["pools"][j];
            assert_eq!(original["name"], row["name"]);
            let observed = &original["state"];
            let c = getters(&p).unwrap();
            assert_eq!(m.circuit_breakers.as_ref(), Some(&c));
            for (i, t) in c.tokens.iter().enumerate() {
                let slot = source["control_storage"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|r| {
                        r["address"] == p.pool_id && r["kind"] == "circuit" && r["token"] == t.token
                    })
                    .unwrap();
                let hex = slot["value"].as_str().unwrap().strip_prefix("0x").unwrap();
                let word = if hex.is_empty() {
                    BigUint::zero()
                } else {
                    BigUint::parse_bytes(hex.as_bytes(), 16).unwrap()
                };
                assert_eq!(word, t.state_word.0);
                let w = &s.weights[i].0;
                assert_eq!(observed["weights"][i], w.to_string());
                assert_eq!(observed["scales"][i], s.assets[i].scaling.to_string());
                let getter = observed["getters"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|g| {
                        g["to"] == p.pool_id
                            && g["method"] == "getCircuitBreakerState"
                            && g["args"][0] == t.token
                    })
                    .unwrap();
                let values = [
                    &t.reference_bpt_price,
                    &t.reference_weight,
                    &t.lower_percentage,
                    &t.upper_percentage,
                    &t.lower_bpt_price_bound,
                    &t.upper_bpt_price_bound,
                ]
                .map(ToString::to_string);
                assert_eq!(getter["decoded"], serde_json::json!(values));
                for call in source["circuit_math_calls"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter(|r| r["pool_name"] == row["name"] && r["token"] == t.token)
                {
                    let lower = call["is_lower"].as_bool().unwrap();
                    assert_eq!(call["ratio"], ratio(&word, w, lower).unwrap().to_string());
                    ratios += 1;
                }
                views += 1;
            }
            if checkpoint {
                let before: Pool =
                    serde_json::from_value(banks[k - 1]["pools"][j]["pool"].clone()).unwrap();
                let projected = reclock(&before, m.block_number, m.timestamp).unwrap();
                assert_eq!(projected, derived(&before, &p));
                assert_eq!(
                    production::reclock(&before, m.block_number, m.timestamp).unwrap(),
                    projected
                );
                clocks += 1;
            }
        }
    }
    assert_eq!((views, ratios, clocks), (1800, 1366, 26));
    drop(raw);
    let wire = fixture("managed-v2-breaker-wire.json");
    let snapshot = wire["snapshot"]["pools"].as_array().unwrap();
    assert_eq!(snapshot.len(), 1);
    for value in snapshot {
        let p: Pool = serde_json::from_value(value.clone()).unwrap();
        let (block, time) = now(state(&p));
        verify(&p).unwrap();
        assert_eq!(
            reclock(&p, block, time).unwrap(),
            production::reclock(&p, block, time).unwrap()
        );
    }
    assert_eq!(replay_banks(&pools), (80, 110, 41, 13));
}

// Encode a genuine setCircuitBreaker word. A percentage below one is legal
// for either side when its opposite is disabled. Its adjusted ratio r < 1
// makes every integer target representable. Invert the final directed
// rounding by choosing floor(target/r) for a lower, ceil for an upper.
fn word_at(w: &BigUint, target: &BigUint, lower: bool, dynamic: bool) -> BigUint {
    let unit = BigUint::from(ONE);
    let pct = &unit * 9u8 / 10u8;
    let reference = if dynamic { w + ONE / 20 } else { w.clone() };
    let power = if lower { pow_up } else { pow_down };
    let adjusted = power(&pct, &(&unit - &reference)).unwrap();
    let compressed = adjusted * u32::MAX / (&unit * 10u8);
    let mut word = (&reference << 32usize)
        | ((&pct >> 48usize) << if lower { 0usize } else { 16usize })
        | (compressed << if lower { 192usize } else { 224usize });
    let r = ratio(&word, w, lower).unwrap();
    let stored = if lower {
        target * ONE / r
    } else {
        up(&(target * ONE), &r)
    };
    assert!(stored.bits() <= 96);
    word |= stored << 96usize;
    assert_eq!(bound(&word, w, lower).unwrap(), *target);
    word
}

fn template() -> &'static Pool {
    static BASE: OnceLock<Pool> = OnceLock::new();
    BASE.get_or_init(|| {
        let v = fixture("managed-v2-breaker-pools.json");
        serde_json::from_value(v["banks"][0]["pools"][0]["pool"].clone()).unwrap()
    })
}

const TRADED: usize = 2;

// Use the initialized three-token bank (weights 50/30/20) as identity.
// A small supply and traded balance near 0.65*S keep the price changes
// resolvable even for one wei. Fixing a BPT amount uses 8-decimal token
// units, so the callback's internal delta survives even a zero raw payout.
fn boundary_pool(seed: &mut u64, fixed_bpt: bool) -> Pool {
    let mut p = template().clone();
    let s = p.multi_asset.as_mut().unwrap();
    let m = s.managed_v2.as_mut().unwrap();
    let supply = 1_000_000_000_000 + next_random(seed) % 1_000_000_000_000;
    m.virtual_supply = Amount(supply.into());
    m.actual_supply = m.virtual_supply.clone();
    m.total_supply = Amount(&m.vault_bpt_cash.0 + supply);
    if !fixed_bpt {
        let word = &mut m.schedule.as_mut().unwrap().tokens[TRADED].state_word.0;
        *word = field(word, 0, 128);
        s.assets[TRADED].scaling = Amount(ONE.into());
    }
    let totals = [
        supply + next_random(seed) % supply,
        5 + next_random(seed) % 10,
        supply * (620 + next_random(seed) % 70) / 1000 / if fixed_bpt { 10_000_000_000 } else { 1 },
    ];
    for (k, total) in totals.into_iter().enumerate() {
        let amount = Amount(total.into());
        s.assets[k].balance = amount.clone();
        m.token_info[k].cash = amount.clone();
        m.token_info[k].vault_actual_balance = amount;
    }
    (p.reserve0, p.reserve1) = (Amount(totals[0].into()), Amount(totals[1].into()));
    p
}

#[test]
fn random_breaker_maximum_and_exact_equality_for_every_bpt_direction() {
    for join in [true, false] {
        for out in [true, false] {
            for traded in [true, false] {
                // A deposit dilutes the traded asset's price and increases
                // all untouched prices. A withdrawal reverses both changes.
                let falling = join == traded;
                let mut seed = 0x871a_eb42_1dfa_2b80
                    | ((join as u64) << 2)
                    | ((out as u64) << 1)
                    | traded as u64;
                let mut hits = [[0; 2]; 2];
                for sample in 0..30 {
                    let p = boundary_pool(&mut seed, join == out);
                    let k = if traded { TRADED } else { sample % 2 };
                    let e = BptExecution {
                        sender: ACTOR,
                        recipient: ACTOR,
                        block_number: state(&p).block_number + 1,
                        timestamp: state(&p).timestamp + 60 + next_random(&mut seed) % 86400,
                    };
                    let projected = reclock(&p, e.block_number, e.timestamp).unwrap();
                    let m = state(&projected);
                    assert!(!m.pending_aum.0.is_zero());
                    let w = &projected.multi_asset.as_ref().unwrap().weights[k].0;
                    let b = balance(&projected, k);
                    // This bisection uses just the independent amount oracle
                    // and directed price divisions, separate from side().
                    let current = |amount: u64, lower: bool| {
                        let q = price(&projected, join, out, TRADED, &amount.into()).unwrap();
                        let n = if join {
                            &m.actual_supply.0 + q.output
                        } else {
                            &m.actual_supply.0 - q.input
                        } * w;
                        let d = if !traded {
                            b.clone()
                        } else if join {
                            &b + q.scaled
                        } else {
                            &b - q.scaled
                        };
                        if lower {
                            n / d
                        } else {
                            up(&n, &d)
                        }
                    };
                    let dynamic = sample % 3 == 0;
                    // The opposite side has a minimum recovery amount B:
                    // B-1 trips and B succeeds. In particular, an untouched
                    // price cannot fall on a join or rise on an exit.
                    for lower in [falling, !falling] {
                        let maximum = lower == falling;
                        let target = current(200 + next_random(&mut seed) % 3000, lower);
                        let word = word_at(w, &target, lower, dynamic);
                        let limit = bound(&word, w, lower).unwrap();
                        let passes = |n| {
                            if lower {
                                current(n, lower) >= limit
                            } else {
                                current(n, lower) <= limit
                            }
                        };
                        let (mut lo, mut hi) = (1u64, 4096u64);
                        assert_eq!((passes(lo), passes(hi)), (maximum, !maximum));
                        while hi - lo > 1 {
                            let mid = (lo + hi) / 2;
                            if passes(mid) == maximum {
                                lo = mid;
                            } else {
                                hi = mid;
                            }
                        }
                        let (ok, rejected) = if maximum { (lo, hi) } else { (hi, lo) };
                        assert_eq!(current(ok, lower), limit);
                        // The rejected amount must settle when the sole bound is off.
                        compare(&p, join, out, TRADED, &rejected.into(), e).unwrap();
                        let mut active = p.clone();
                        install(&mut active, k, word);
                        compare(&active, join, out, TRADED, &ok.into(), e).unwrap();
                        assert_eq!(
                            compare(&active, join, out, TRADED, &rejected.into(), e).unwrap_err(),
                            TRIP
                        );
                        hits[maximum as usize][dynamic as usize] += 1;
                    }
                }
                assert_eq!(hits, [[20, 10]; 2]);
                println!("breaker join={join} exact_out={out} traded={traded} max_is_lower={falling} equality B-1/B and A/A+1 cached/dynamic={hits:?}");
            }
        }
    }
}

#[test]
fn random_breaker_single_fault_rejections() {
    let mut seed = 0xebab_2a13_0173_f597;
    let mut counts = [0; 3];
    for _ in 0..12 {
        let mut p = boundary_pool(&mut seed, false);
        let e = BptExecution {
            sender: ACTOR,
            recipient: ACTOR,
            block_number: state(&p).block_number,
            timestamp: state(&p).timestamp,
        };
        let w = &p.multi_asset.as_ref().unwrap().weights[0].0;
        let word = word_at(w, &BigUint::from(ONE / 10), true, true);
        install(&mut p, 0, word);
        let probe = |pool: &Pool| compare(pool, true, false, TRADED, &BigUint::one(), e);
        assert!(probe(&p).unwrap().amount_out.0.is_zero());
        for (k, code) in [STALE, EMPTY, WIDTH].into_iter().enumerate() {
            let mut bad = p.clone();
            let m = state_mut(&mut bad);
            match code {
                STALE => {
                    m.circuit_breakers.as_mut().unwrap().tokens[0]
                        .lower_bpt_price_bound
                        .0 += 1u8;
                }
                EMPTY => {
                    // Empty just the untouched token and mirror its reserve.
                    m.token_info[0].cash = Amount::zero();
                    bad.multi_asset.as_mut().unwrap().assets[0].balance = Amount::zero();
                    bad.reserve0 = Amount::zero();
                }
                WIDTH => {
                    // Dust with no BPT output isolates the price numerator's
                    // overflow from all products in the join amount kernel.
                    m.virtual_supply.0 <<= 166usize;
                    m.actual_supply = m.virtual_supply.clone();
                    m.total_supply.0 = &m.virtual_supply.0 + &m.vault_bpt_cash.0;
                }
                _ => unreachable!(),
            }
            assert_eq!(probe(&bad).unwrap_err(), code);
            counts[k] += 1;
        }
    }
    assert_eq!(counts, [12; 3]);
}
