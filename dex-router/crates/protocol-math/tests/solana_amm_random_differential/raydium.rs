//! Independent randomized Raydium CP-Swap differential checks.
//!
//! The arithmetic in this file is deliberately kept separate from the router
//! implementation. A reference quote is produced first, including every
//! ledger transition, and only then is the production quote invoked.
use num_bigint::BigUint;
use std::collections::BTreeMap;
use xone_domain::{Amount, Pool};
use xone_protocol_math::raydium;

const M: u128 = 1_000_000;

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

fn ceil_mul(n: u128, rate: u64) -> Result<u128, &'static str> {
    n.checked_mul(u128::from(rate))
        .and_then(|v| v.checked_add(M - 1))
        .map(|v| v / M)
        .ok_or("RAYDIUM_ARITHMETIC")
}
fn floor_mul(n: u128, rate: u64) -> Result<u128, &'static str> {
    n.checked_mul(u128::from(rate))
        .map(|v| v / M)
        .ok_or("RAYDIUM_ARITHMETIC")
}
fn pre_fee(n: u128, rate: u64) -> Result<u128, &'static str> {
    let denominator = M
        .checked_sub(u128::from(rate))
        .filter(|v| *v > 0)
        .ok_or("RAYDIUM_ARITHMETIC")?;
    n.checked_mul(M)
        .and_then(|v| v.checked_add(denominator - 1))
        .map(|v| v / denominator)
        .ok_or("RAYDIUM_ARITHMETIC")
}
fn error_code(e: &xone_domain::Error) -> String {
    e.0.clone()
}
fn count_error(counts: &mut BTreeMap<String, usize>, error: &str) {
    *counts.entry(error.to_owned()).or_default() += 1;
}

fn fixtures() -> Vec<Pool> {
    let f: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/raydium-quotes.json"
    ))
    .unwrap();
    f["cases"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| {
            if c["expected"]["reverted"].as_bool().unwrap_or(false) {
                return None;
            }
            let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
            p.validate().ok().map(|_| p)
        })
        .collect()
}

/// Build a fresh valid state for every sample. The selected fixture supplies
/// identities and account layout, while balances and all fee components are
/// regenerated here.
fn random_pool(base: &Pool, rng: &mut Rng) -> Pool {
    let mut p = base.clone();
    p.fee_numerator = match rng.next() % 8 {
        0 => 0,
        1 => 1,
        2 => 2_500,
        3 => 333_333,
        4 => 500_000,
        5 => 678_901,
        6 => 900_000,
        _ => 999_999,
    };
    let s = p.raydium_cpmm.as_mut().unwrap();
    s.protocol_fee_rate = rng.range(0, 600_001);
    s.fund_fee_rate = rng.range(0, 1_000_001 - s.protocol_fee_rate);
    s.creator_fee_rate = match rng.next() % 7 {
        0 => 0,
        1 => 1,
        2 => 500,
        3 => 6_789,
        4 => 250_000,
        5 => 500_000,
        _ => 900_000,
    };
    s.creator_fee_share_rate = rng.range(0, 1_000_001);
    s.creator_fee_enabled = rng.next() & 1 == 1;
    s.creator_fee_on = (rng.next() % 3) as u32;

    let fee0 = rng.range(0, 2_000_000);
    let fee1 = rng.range(0, 2_000_000);
    let p0 = fee0 / 3;
    let f0 = fee0 / 3;
    let c0 = fee0 - p0 - f0;
    let p1 = fee1 / 3;
    let f1 = fee1 / 3;
    let c1 = fee1 - p1 - f1;
    s.protocol_fees0 = p0;
    s.fund_fees0 = f0;
    s.creator_fees0 = c0;
    s.protocol_fees1 = p1;
    s.fund_fees1 = f1;
    s.creator_fees1 = c1;
    let net0 = rng.range(2_000_000_000, 8_000_000_000_000);
    let net1 = rng.range(2_000_000_000, 8_000_000_000_000);
    s.raw_vault0 = net0 + fee0;
    s.raw_vault1 = net1 + fee1;
    p.reserve0 = Amount(net0.into());
    p.reserve1 = Amount(net1.into());
    p
}

#[derive(Clone, Copy, Debug)]
struct Calc {
    out: u64,
    net_input: u128,
    curve_output: u128,
    trade_fee: u128,
    creator_fee: u128,
    on_input: bool,
}

fn mode(s: &xone_domain::raydium::RaydiumCPMMState, zero: bool) -> Result<bool, &'static str> {
    match s.creator_fee_on {
        0 => Ok(true),
        1 => Ok(zero),
        2 => Ok(!zero),
        _ => Err("RAYDIUM_VERSION_OR_BANK"),
    }
}

fn reserves(s: &xone_domain::raydium::RaydiumCPMMState) -> Result<(u64, u64), &'static str> {
    s.net_reserves()
        .map_err(|e| Box::leak(e.0.into_boxed_str()) as &'static str)
}

fn calc_in(p: &Pool, dx: u64, zero: bool) -> Result<Calc, &'static str> {
    if dx == 0 {
        return Err("ZERO_INPUT");
    }
    let s = p.raydium_cpmm.as_ref().ok_or("RAYDIUM_STATE_REQUIRED")?;
    if s.creator_fee_on > 2 {
        return Err("RAYDIUM_VERSION_OR_BANK");
    }
    let (r0, r1) = reserves(s)?;
    let (rin, rout) = if zero { (r0, r1) } else { (r1, r0) };
    if rin == 0 || rout == 0 {
        return Err("INSUFFICIENT_LIQUIDITY");
    }
    let on_input = mode(s, zero)?;
    let cr = if s.creator_fee_enabled {
        s.creator_fee_rate
    } else {
        0
    };
    let (net_input, trade_fee, mut creator_fee) = if on_input {
        let sum = p
            .fee_numerator
            .checked_add(cr)
            .ok_or("RAYDIUM_ARITHMETIC")?;
        let total = ceil_mul(u128::from(dx), sum)?;
        let creator = total
            .checked_mul(u128::from(cr))
            .and_then(|n| n.checked_div(u128::from(sum)))
            .ok_or("RAYDIUM_ARITHMETIC")?;
        (
            u128::from(dx)
                .checked_sub(total)
                .ok_or("RAYDIUM_ARITHMETIC")?,
            total - creator,
            creator,
        )
    } else {
        let total = ceil_mul(u128::from(dx), p.fee_numerator)?;
        (
            u128::from(dx)
                .checked_sub(total)
                .ok_or("RAYDIUM_ARITHMETIC")?,
            total,
            0,
        )
    };
    let curve_output = net_input
        .checked_mul(u128::from(rout))
        .and_then(|n| n.checked_div(u128::from(rin) + net_input))
        .ok_or("RAYDIUM_ARITHMETIC")?;
    if !on_input {
        creator_fee = ceil_mul(curve_output, cr)?;
    }
    let out = curve_output
        .checked_sub(if on_input { 0 } else { creator_fee })
        .ok_or("RAYDIUM_ARITHMETIC")?;
    let out = u64::try_from(out).map_err(|_| "RAYDIUM_U64_OVERFLOW")?;
    if out == 0 {
        return Err("INSUFFICIENT_OUTPUT");
    }
    Ok(Calc {
        out,
        net_input,
        curve_output,
        trade_fee,
        creator_fee,
        on_input,
    })
}

fn calc_out(p: &Pool, target: u64, zero: bool) -> Result<(u64, Calc), &'static str> {
    if target == 0 {
        return Err("EXACT_OUT_ZERO_OUTPUT");
    }
    let s = p.raydium_cpmm.as_ref().ok_or("RAYDIUM_STATE_REQUIRED")?;
    if s.creator_fee_on > 2 {
        return Err("RAYDIUM_VERSION_OR_BANK");
    }
    let (r0, r1) = reserves(s)?;
    let (rin, rout) = if zero { (r0, r1) } else { (r1, r0) };
    if rin == 0 || rout == 0 {
        return Err("INSUFFICIENT_LIQUIDITY");
    }
    let on_input = mode(s, zero)?;
    let cr = if s.creator_fee_enabled {
        s.creator_fee_rate
    } else {
        0
    };
    let curve_output = if on_input {
        u128::from(target)
    } else {
        pre_fee(u128::from(target), cr)?
    };
    let denominator = u128::from(rout)
        .checked_sub(curve_output)
        .filter(|v| *v > 0)
        .ok_or("EXACT_OUT_LIQUIDITY_BOUND")?;
    let net_input = u128::from(rin)
        .checked_mul(curve_output)
        .and_then(|n| n.checked_add(denominator - 1))
        .map(|n| n / denominator)
        .ok_or("RAYDIUM_ARITHMETIC")?;
    let (gross, trade_fee, creator_fee) = if on_input {
        let sum = p
            .fee_numerator
            .checked_add(cr)
            .ok_or("RAYDIUM_ARITHMETIC")?;
        if sum >= M as u64 {
            return Err("RAYDIUM_ARITHMETIC");
        }
        let gross = pre_fee(net_input, sum)?;
        let total = gross.checked_sub(net_input).ok_or("RAYDIUM_ARITHMETIC")?;
        let creator = total
            .checked_mul(u128::from(cr))
            .and_then(|n| n.checked_div(u128::from(sum)))
            .ok_or("RAYDIUM_ARITHMETIC")?;
        (gross, total - creator, creator)
    } else {
        let gross = pre_fee(net_input, p.fee_numerator)?;
        (gross, gross - net_input, curve_output - u128::from(target))
    };
    let gross = u64::try_from(gross).map_err(|_| "RAYDIUM_U64_OVERFLOW")?;
    Ok((
        gross,
        Calc {
            out: target,
            net_input,
            curve_output,
            trade_fee,
            creator_fee,
            on_input,
        },
    ))
}

fn settle_ref(p: &Pool, dx: u64, zero: bool, c: Calc) -> Result<Pool, &'static str> {
    let mut n = p.clone();
    let s = n.raydium_cpmm.as_mut().ok_or("RAYDIUM_STATE_REQUIRED")?;
    let protocol = u64::try_from(floor_mul(c.trade_fee, s.protocol_fee_rate)?)
        .map_err(|_| "RAYDIUM_U64_OVERFLOW")?;
    let fund = u64::try_from(floor_mul(c.trade_fee, s.fund_fee_rate)?)
        .map_err(|_| "RAYDIUM_U64_OVERFLOW")?;
    let creator = u64::try_from(c.creator_fee).map_err(|_| "RAYDIUM_U64_OVERFLOW")?;
    let (r0, r1) = reserves(s)?;
    let before = u128::from(if zero { r0 } else { r1 }) * u128::from(if zero { r1 } else { r0 });
    let after = (u128::from(if zero { r0 } else { r1 }) + c.net_input)
        * (u128::from(if zero { r1 } else { r0 }) - c.curve_output);
    if after < before {
        return Err("RAYDIUM_INVARIANT");
    }
    if zero {
        s.protocol_fees0 = s
            .protocol_fees0
            .checked_add(protocol)
            .ok_or("RAYDIUM_U64_OVERFLOW")?;
        s.fund_fees0 = s
            .fund_fees0
            .checked_add(fund)
            .ok_or("RAYDIUM_U64_OVERFLOW")?;
        if c.on_input {
            s.creator_fees0 = s
                .creator_fees0
                .checked_add(creator)
                .ok_or("RAYDIUM_U64_OVERFLOW")?;
        } else {
            s.creator_fees1 = s
                .creator_fees1
                .checked_add(creator)
                .ok_or("RAYDIUM_U64_OVERFLOW")?;
        }
        s.raw_vault0 = s.raw_vault0.checked_add(dx).ok_or("RAYDIUM_U64_OVERFLOW")?;
        s.raw_vault1 = s
            .raw_vault1
            .checked_sub(c.out)
            .ok_or("RAYDIUM_ARITHMETIC")?;
    } else {
        s.protocol_fees1 = s
            .protocol_fees1
            .checked_add(protocol)
            .ok_or("RAYDIUM_U64_OVERFLOW")?;
        s.fund_fees1 = s
            .fund_fees1
            .checked_add(fund)
            .ok_or("RAYDIUM_U64_OVERFLOW")?;
        if c.on_input {
            s.creator_fees1 = s
                .creator_fees1
                .checked_add(creator)
                .ok_or("RAYDIUM_U64_OVERFLOW")?;
        } else {
            s.creator_fees0 = s
                .creator_fees0
                .checked_add(creator)
                .ok_or("RAYDIUM_U64_OVERFLOW")?;
        }
        s.raw_vault1 = s.raw_vault1.checked_add(dx).ok_or("RAYDIUM_U64_OVERFLOW")?;
        s.raw_vault0 = s
            .raw_vault0
            .checked_sub(c.out)
            .ok_or("RAYDIUM_ARITHMETIC")?;
    }
    s.recent_epoch = s.bank_epoch;
    let (a, b) = reserves(s)?;
    n.reserve0 = Amount(a.into());
    n.reserve1 = Amount(b.into());
    Ok(n)
}

fn assert_post(actual: &Pool, expected: &Pool) {
    assert_eq!(actual.reserve0, expected.reserve0);
    assert_eq!(actual.reserve1, expected.reserve1);
    let a = actual.raydium_cpmm.as_ref().unwrap();
    let e = expected.raydium_cpmm.as_ref().unwrap();
    assert_eq!(a.raw_vault0, e.raw_vault0);
    assert_eq!(a.raw_vault1, e.raw_vault1);
    assert_eq!(a.protocol_fees0, e.protocol_fees0);
    assert_eq!(a.protocol_fees1, e.protocol_fees1);
    assert_eq!(a.fund_fees0, e.fund_fees0);
    assert_eq!(a.fund_fees1, e.fund_fees1);
    assert_eq!(a.creator_fees0, e.creator_fees0);
    assert_eq!(a.creator_fees1, e.creator_fees1);
    assert_eq!(a.recent_epoch, e.recent_epoch);
    assert_eq!(actual, expected);
}

#[test]
fn raydium_random_exact_in_and_exact_out_both_directions() {
    let all = fixtures();
    assert!(all.len() >= 5);
    let mut rng = Rng::new(0x9e3779b97f4a7c15);
    let mut exact_in = [0usize; 2];
    let mut exact_out = [0usize; 2];
    let mut creator_modes = [[0usize; 3]; 2];
    let mut rejected = [0usize; 5]; // zero, dust, liquidity/max+1, parameter, overflow
    let mut error_counts = BTreeMap::new();

    for i in 0..1_200 {
        let base = &all[(rng.next() as usize) % all.len()];
        let p = random_pool(base, &mut rng);
        let zero = i & 1 == 0;
        let s = p.raydium_cpmm.as_ref().unwrap();
        let (r0, r1) = s.net_reserves().unwrap();
        let reserve = if zero { r0 } else { r1 };
        let input = rng.range(10_000, (reserve / 10).max(10_001));
        let expected = calc_in(&p, input, zero)
            .and_then(|c| settle_ref(&p, input, zero, c).map(|next| (c, next)));
        let actual = raydium::quote_exact_in(&p, &Amount(input.into()), zero);
        match (expected, actual) {
            (Ok((c, next)), Ok(q)) => {
                assert_eq!(q.amount_out, Amount(c.out.into()));
                assert_eq!(q.consumed_in, Amount(input.into()));
                assert_post(&q.next_pool, &next);
                exact_in[zero as usize] += 1;
                creator_modes[zero as usize][s.creator_fee_on as usize] += 1;
            }
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a), "raydium exact-in i={i}");
                count_error(&mut error_counts, e);
            }
            (Err(e), Ok(_)) => panic!("reference rejected {e}, production accepted at {i}"),
            (Ok(_), Err(e)) => panic!("reference accepted, production rejected {e} at {i}"),
        }
    }

    for i in 0..1_200 {
        let base = &all[(rng.next() as usize) % all.len()];
        let p = random_pool(base, &mut rng);
        let zero = i & 1 == 0;
        let s = p.raydium_cpmm.as_ref().unwrap();
        let (r0, r1) = s.net_reserves().unwrap();
        let reserve = if zero { r1 } else { r0 };
        let target = rng.range(1_000, (reserve / 10).max(2_001));
        let expected = calc_out(&p, target, zero)
            .and_then(|(need, c)| settle_ref(&p, need, zero, c).map(|next| (need, c, next)));
        let actual = raydium::quote_exact_out(&p, &Amount(target.into()), zero);
        match (expected, actual) {
            (Ok((need, _c, next)), Ok(q)) => {
                assert_eq!(q.amount_in, Amount(need.into()));
                assert_eq!(q.amount_out, Amount(target.into()));
                assert_post(&q.next_pool, &next);
                let f = calc_in(&p, need, zero).unwrap();
                assert!(f.out >= target);
                if need > 1 {
                    match (
                        calc_in(&p, need - 1, zero),
                        raydium::quote_exact_in(&p, &Amount((need - 1).into()), zero),
                    ) {
                        (Ok(reference), Ok(production)) => {
                            assert!(reference.out < target);
                            assert!(production.amount_out < Amount(target.into()));
                        }
                        (Err(reference), Err(production)) => {
                            assert_eq!(reference, error_code(&production));
                            count_error(&mut error_counts, reference);
                        }
                        (Err(reference), Ok(_)) => {
                            panic!(
                                "reference predecessor rejected {reference}, production accepted"
                            )
                        }
                        (Ok(_), Err(error)) => {
                            panic!("reference predecessor accepted, production rejected {error}")
                        }
                    }
                }
                exact_out[zero as usize] += 1;
                creator_modes[zero as usize][s.creator_fee_on as usize] += 1;
            }
            (Err(e), Err(a)) => {
                assert_eq!(e, error_code(&a), "raydium exact-out i={i}");
                count_error(&mut error_counts, e);
            }
            (Err(e), Ok(_)) => {
                panic!("reference rejected {e}, production accepted at exact-out {i}")
            }
            (Ok(_), Err(e)) => {
                panic!("reference accepted, production rejected {e} at exact-out {i}")
            }
        }
    }

    // Targets from a real output, near the maximum, and maximum + 1.
    for zero in [true, false] {
        for k in 0..40 {
            let p = random_pool(&all[(rng.next() as usize) % all.len()], &mut rng);
            let s = p.raydium_cpmm.as_ref().unwrap();
            let (r0, r1) = s.net_reserves().unwrap();
            let reserve = if zero { r1 } else { r0 };
            let probe_input = (if zero { r0 } else { r1 }) / 20;
            let target = if k % 2 == 0 {
                calc_in(&p, probe_input.max(10_001), zero)
                    .map(|v| v.out)
                    .unwrap_or((reserve / 100).max(1))
            } else {
                reserve.saturating_sub(1)
            };
            let expected =
                calc_out(&p, target, zero).and_then(|(need, c)| settle_ref(&p, need, zero, c));
            let actual = raydium::quote_exact_out(&p, &Amount(target.into()), zero);
            match (expected, actual) {
                (Ok(next), Ok(q)) => {
                    assert_post(&q.next_pool, &next);
                    assert_eq!(q.amount_out, Amount(target.into()));
                }
                (Err(e), Err(a)) => assert_eq!(e, error_code(&a)),
                (Err(e), Ok(_)) => {
                    panic!("reference rejected {e}, production accepted near maximum")
                }
                (Ok(_), Err(e)) => {
                    panic!("reference accepted, production rejected near maximum {e}")
                }
            }
            let too_high = reserve;
            let expected = calc_out(&p, too_high, zero);
            let actual = raydium::quote_exact_out(&p, &Amount(too_high.into()), zero);
            assert_eq!(
                expected.err(),
                actual.as_ref().err().map(error_code).as_deref()
            );
            assert!(actual.is_err());
            rejected[2] += 1;
        }
    }

    // Each second quote starts from the production post-state.
    let mut continuous = [[0usize; 2]; 2];
    for initial_zero in [true, false] {
        let mut done = 0;
        while done < 100 {
            let mut prior = random_pool(&all[(rng.next() as usize) % all.len()], &mut rng);
            let s = prior.raydium_cpmm.as_ref().unwrap();
            let (r0, r1) = reserves(s).unwrap();
            let reserve = if initial_zero { r0 } else { r1 };
            let first_input = rng.range(10_001, (reserve / 100).max(10_002));
            let first = match (
                calc_in(&prior, first_input, initial_zero).and_then(|c| {
                    settle_ref(&prior, first_input, initial_zero, c).map(|next| (c, next))
                }),
                raydium::quote_exact_in(&prior, &Amount(first_input.into()), initial_zero),
            ) {
                (Ok((c, e)), Ok(q)) => {
                    assert_eq!(q.amount_out, Amount(c.out.into()));
                    assert_post(&q.next_pool, &e);
                    q
                }
                (Err(e), Err(a)) => {
                    assert_eq!(e, error_code(&a));
                    continue;
                }
                (Err(e), Ok(_)) => panic!("first reference rejected {e}"),
                (Ok(_), Err(e)) => panic!("first production rejected {e}"),
            };
            prior = first.next_pool;
            let second_zero = if done % 2 == 0 {
                initial_zero
            } else {
                !initial_zero
            };
            let s = prior.raydium_cpmm.as_ref().unwrap();
            let (r0, r1) = reserves(s).unwrap();
            let reserve = if second_zero { r0 } else { r1 };
            let input = rng.range(10_001, (reserve / 100).max(10_002));
            match (
                calc_in(&prior, input, second_zero)
                    .and_then(|c| settle_ref(&prior, input, second_zero, c).map(|next| (c, next))),
                raydium::quote_exact_in(&prior, &Amount(input.into()), second_zero),
            ) {
                (Ok((c, e)), Ok(q)) => {
                    assert_eq!(q.amount_out, Amount(c.out.into()));
                    assert_post(&q.next_pool, &e);
                    continuous[initial_zero as usize][second_zero as usize] += 1
                }
                (Err(e), Err(a)) => {
                    assert_eq!(e, error_code(&a));
                    continue;
                }
                (Err(e), Ok(_)) => panic!("second reference rejected {e}"),
                (Ok(_), Err(e)) => panic!("second production rejected {e}"),
            };
            done += 1;
        }
    }
    assert!(continuous.iter().flatten().all(|n| *n >= 50));
    eprintln!("raydium continuous={continuous:?}");
    for zero in [true, false] {
        for _ in 0..10 {
            let p = random_pool(&all[(rng.next() as usize) % all.len()], &mut rng);
            let e = calc_in(&p, 0, zero);
            let a = raydium::quote_exact_in(&p, &Amount::zero(), zero);
            match (e, a) {
                (Err(reference), Err(production)) => {
                    assert_eq!(reference, error_code(&production));
                    count_error(&mut error_counts, reference);
                }
                (Err(reference), Ok(_)) => {
                    panic!("zero-input reference rejected {reference}, production accepted")
                }
                (Ok(_), Err(production)) => {
                    panic!(
                        "zero-input reference accepted, production rejected {}",
                        error_code(&production)
                    )
                }
                (Ok(_), Ok(_)) => panic!("zero-input case unexpectedly accepted"),
            }
            rejected[0] += 1;
            let mut dust_pool = p.clone();
            let dust_state = dust_pool.raydium_cpmm.as_mut().unwrap();
            if zero {
                let fees =
                    dust_state.protocol_fees1 + dust_state.fund_fees1 + dust_state.creator_fees1;
                dust_state.raw_vault1 = fees + 1;
                dust_pool.reserve1 = Amount(1u64.into());
            } else {
                let fees =
                    dust_state.protocol_fees0 + dust_state.fund_fees0 + dust_state.creator_fees0;
                dust_state.raw_vault0 = fees + 1;
                dust_pool.reserve0 = Amount(1u64.into());
            }
            let e = calc_in(&dust_pool, 1, zero);
            let a = raydium::quote_exact_in(&dust_pool, &Amount(1u64.into()), zero);
            match (e, a) {
                (Err(reference), Err(production)) => {
                    assert_eq!(reference, error_code(&production));
                    count_error(&mut error_counts, reference);
                }
                (Err(reference), Ok(_)) => {
                    panic!("dust reference rejected {reference}, production accepted")
                }
                (Ok(_), Err(production)) => {
                    panic!(
                        "dust reference accepted, production rejected {}",
                        error_code(&production)
                    )
                }
                (Ok(_), Ok(_)) => panic!("dust case unexpectedly accepted"),
            }
            rejected[1] += 1;
            let mut invalid = p.clone();
            invalid.raydium_cpmm.as_mut().unwrap().creator_fee_on = 3;
            let e = calc_in(&invalid, 10_000, zero);
            let a = raydium::quote_exact_in(&invalid, &Amount(10_000u64.into()), zero);
            match (e, a) {
                (Err(reference), Err(production)) => {
                    assert_eq!(reference, error_code(&production));
                    count_error(&mut error_counts, reference);
                }
                (Err(reference), Ok(_)) => {
                    panic!("invalid-parameter reference rejected {reference}, production accepted")
                }
                (Ok(_), Err(production)) => {
                    panic!(
                        "invalid-parameter reference accepted, production rejected {}",
                        error_code(&production)
                    )
                }
                (Ok(_), Ok(_)) => panic!("invalid-parameter case unexpectedly accepted"),
            }
            rejected[3] += 1;
            let huge = Amount(BigUint::from(u64::MAX) + BigUint::from(1u64));
            let a = raydium::quote_exact_in(&p, &huge, zero);
            assert_eq!(
                Some("RAYDIUM_U64_AMOUNT"),
                a.as_ref().err().map(error_code).as_deref()
            );
            count_error(&mut error_counts, "RAYDIUM_U64_AMOUNT");
            rejected[4] += 1;
        }
    }
    assert!(exact_in[0] >= 200 && exact_in[1] >= 200);
    assert!(exact_out[0] >= 200 && exact_out[1] >= 200);
    assert!(creator_modes.iter().all(|m| m.iter().all(|n| *n >= 10)));
    assert!(rejected.iter().all(|n| *n >= 10));
    eprintln!("raydium exact_in={exact_in:?} exact_out={exact_out:?} creator_modes={creator_modes:?} rejected={rejected:?} errors={error_counts:?}");
}
