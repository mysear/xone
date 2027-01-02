#[path = "reference.rs"]
mod reference;

use super::*;
use crate::work_budget;
use num_bigint::BigUint;
use serde_json::json;
use std::time::{Duration, Instant};
use xone_domain::v2_swap;

fn pool(pancake: bool) -> Pool {
    let address = |n: u8| format!("0x{n:040x}");
    let (pair, factory) = if pancake {
        (v2_swap::PANCAKE_PAIR_CODE_SHA256, v2_swap::PANCAKE_FACTORY_CODE_SHA256)
    } else {
        (v2_swap::PAIR_CODE_SHA256, v2_swap::FACTORY_CODE_SHA256)
    };
    serde_json::from_value(json!({
        "chain_key": if pancake { "evm:56" } else { "evm:31337" },
        "protocol": if pancake { "pancake-v2" } else { PROFILE },
        "adapter_version": if pancake { "pancake-v2/core-1" } else { v2_swap::ADAPTER },
        "fee_numerator": if pancake { 25 } else { 3 },
        "fee_denominator": if pancake { 10000 } else { 1000 },
        "pool_id": address(3), "token0": address(1), "token1": address(2),
        "token_behavior": "standard", "reserve0": "1000", "reserve1": "2000",
        "v2": {
            "factory": if pancake { v2_swap::PANCAKE_FACTORY.into() } else { address(4) },
            "code_sha256": pair,
            "swap": {
                "raw_balance0": "1000", "raw_balance1": "2000",
                "block_timestamp_last": 0, "bank_unix_timestamp": 100,
                "price0_cumulative_last": "0", "price1_cumulative_last": "0",
                "unlocked": true, "bank_block_number": 7,
                "bank_block_hash": format!("0x{}", "ab".repeat(32)),
                "factory_code_sha256": factory
            }
        }
    }))
    .unwrap()
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn reserve(&mut self) -> Amount {
        Amount(BigUint::from(self.next() | 1) << (self.next() % 49))
    }
}

fn fields(swap: Swap) -> (Amount, Amount, Amount, Pool) {
    let Swap { amount_out, consumed_in, remaining_in, next_pool } = swap;
    (amount_out, consumed_in, remaining_in, next_pool)
}

fn compare_quotes(mut rng: Rng, exact_out: bool) {
    let mut pools = [pool(false), pool(true)];
    let limit = BigUint::from(1u8) << 256usize;
    let mut successes = 0;
    for i in 0..100_000 {
        let pool = &mut pools[(rng.next() & 1) as usize];
        let forward = rng.next() & 1 == 0;
        let mut rin = rng.reserve();
        let mut rout = rng.reserve();
        let base = if exact_out { &rout } else { &rin };
        let mut amount = Amount(&base.0 / (2 + rng.next() % 1000));
        let mut raw_in = rin.clone();
        let mut raw_out = rout.clone();
        let bank = 1 + rng.next() % (1 << 34);
        let mut time = if rng.next() & 1 == 0 { bank } else { bank + rng.next() % 10_000 };
        let state = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        state.unlocked = true;
        state.bank_unix_timestamp = bank;
        state.block_timestamp_last = rng.next() as u32;
        let mut price = || {
            let n = rng.next();
            Amount(if n & 1 == 0 { &limit - 1u8 - n } else { n.into() })
        };
        state.price0_cumulative_last = price();
        state.price1_cumulative_last = price();
        match i % 32 {
            0 => rin = Amount::zero(),
            1 => rin = Amount(1u8.into()),
            2 => rout = Amount(((1u128 << 112) - 1).into()),
            3 => rin = Amount((1u128 << 112).into()),
            4 => amount = Amount::zero(),
            5 => amount = Amount(1u8.into()),
            6 => amount = Amount(&limit - 1u8),
            7 => amount = Amount(limit.clone()),
            8 => raw_in = Amount(&limit - 1u8),
            9 => raw_out = Amount::zero(),
            10 => raw_in = Amount((1u128 << 112).into()),
            11 => state.unlocked = false,
            12 => time = bank - 1,
            13 => time = u64::MAX,
            14 => raw_in = Amount(BigUint::from(1u8) << 200usize),
            15 => raw_in = Amount(limit.clone()),
            16 => state.block_timestamp_last = time as u32,
            17..=20 => {
                raw_in.0 += 1 + rng.next() % 1000;
                raw_out.0 += 1 + rng.next() % 1000;
            }
            _ => {}
        }
        if forward {
            (state.raw_balance0, state.raw_balance1) = (raw_in, raw_out);
            (pool.reserve0, pool.reserve1) = (rin, rout);
        } else {
            (state.raw_balance0, state.raw_balance1) = (raw_out, raw_in);
            (pool.reserve0, pool.reserve1) = (rout, rin);
        }

        let (actual, expected) = match (exact_out, time == bank) {
            (false, true) => (
                quote_exact_in(pool, &amount, forward),
                reference::quote_exact_in(pool, &amount, forward),
            ),
            (true, true) => (
                quote_bank_exact_out(pool, &amount, forward),
                reference::quote_bank_exact_out(pool, &amount, forward),
            ),
            (false, false) => (
                quote_exact_in_at(pool, &amount, forward, time),
                reference::quote_exact_in_at(pool, &amount, forward, time),
            ),
            (true, false) => (
                quote_exact_out(pool, &amount, forward, time),
                reference::quote_exact_out(pool, &amount, forward, time),
            ),
        };
        successes += usize::from(actual.is_ok());
        if time == bank {
            let value = if exact_out {
                quote_exact_out_amount(pool, &amount, forward)
            } else {
                quote_exact_in_amount(pool, &amount, forward)
            };
            let full = actual
                .as_ref()
                .map(|s| if exact_out { &s.consumed_in } else { &s.amount_out });
            assert_eq!(value.as_ref(), full, "amount case {i}");
        }
        assert_eq!(actual.map(fields), expected.map(fields), "swap case {i}");
    }
    assert!(successes >= 40_000, "successes: {successes}");
}

#[test]
fn exact_in_matches_biguint() {
    compare_quotes(Rng(0xc3b8_b4ae_1eea_119d), false);
}

#[test]
fn exact_out_matches_biguint() {
    compare_quotes(Rng(0x87ea_e787_05bb_c9df), true);
}

#[test]
fn standalone_boundaries_and_wrapping() {
    let zero = Amount::zero();
    let one = Amount(1u8.into());
    let max = Amount(((1u128 << 112) - 1).into());
    let wide = Amount((1u128 << 112).into());
    let overflow = Amount(BigUint::from(1u8) << 256usize);
    let limit = Amount(&overflow.0 - 1u8);
    let clock = (1u64 << 32) + 1;
    for pancake in [false, true] {
        let mut pool = pool(pancake);
        let state = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        state.block_timestamp_last = u32::MAX;
        state.price0_cumulative_last = limit.clone();
        state.price1_cumulative_last = limit.clone();
        let reserves = [&pool.reserve0, &pool.reserve1];
        let state = pool.v2.as_ref().unwrap().swap.as_ref().unwrap();
        let outputs = [&one, &one];
        let balances = [&Amount(1001u32.into()), &Amount(2001u32.into())];
        let t = settle_swap(reserves, state, outputs, balances, clock).unwrap();
        assert_eq!(t, reference::settle_swap(reserves, state, outputs, balances, clock).unwrap());
        assert_eq!(t.amount0_in, Amount(2u8.into()));
        assert_eq!(t.amount1_in, Amount(2u8.into()));
        assert_eq!(t.state.block_timestamp_last, 1);
        assert!(t.state.price0_cumulative_last < limit && t.state.price1_cumulative_last < limit);
        for r in [&zero, &one, &max, &wide] {
            for value in [&zero, &one, &max, &wide, &limit, &overflow] {
                for time in [0, clock] {
                    for forward in [true, false] {
                        let reserves = [r, &pool.reserve1];
                        let outputs = if forward { [&zero, value] } else { [value, &zero] };
                        let balances = [value, &pool.reserve1];
                        assert_eq!(
                            settle_swap(reserves, state, outputs, balances, time),
                            reference::settle_swap(reserves, state, outputs, balances, time)
                        );
                        assert_eq!(
                            quote_transition(reserves, state, value, forward, time),
                            reference::quote_transition(reserves, state, value, forward, time)
                        );
                    }
                }
            }
        }
    }
}

#[test]
fn simultaneous_arithmetic_faults_keep_error_order() {
    let amount = Amount(100u8.into());
    let max = (BigUint::from(1u8) << 256usize) - 1u8;
    for pancake in [false, true] {
        for forward in [true, false] {
            let mut p = pool(pancake);
            let state = p.v2.as_mut().unwrap().swap.as_mut().unwrap();
            let (fee, scale) = state.swap_fee().unwrap();
            let (incoming, outgoing) = if forward {
                (&mut state.raw_balance0, &mut state.raw_balance1)
            } else {
                (&mut state.raw_balance1, &mut state.raw_balance0)
            };
            *incoming = Amount(max.clone());
            *outgoing = Amount::zero();
            let input = reference::quote_exact_in(&p, &amount, forward).unwrap_err();
            let output = reference::quote_bank_exact_out(&p, &amount, forward).unwrap_err();
            assert_eq!(quote_exact_in(&p, &amount, forward).unwrap_err(), input);
            assert_eq!(quote_exact_in_amount(&p, &amount, forward).unwrap_err(), input);
            assert_eq!(quote_bank_exact_out(&p, &amount, forward).unwrap_err(), output);
            assert_eq!(quote_exact_out_amount(&p, &amount, forward).unwrap_err(), output);

            // A unit output reserve keeps the numerator in range while the denominator overflows.
            let mut p = pool(pancake);
            if forward {
                p.reserve1 = Amount(1u8.into());
            } else {
                p.reserve0 = Amount(1u8.into());
            }
            let amount = Amount(&max / (scale - fee));
            let expected = reference::quote_exact_in(&p, &amount, forward).unwrap_err();
            assert_eq!(expected.0, "V2_SWAP_UINT256_OVERFLOW");
            assert_eq!(quote_exact_in(&p, &amount, forward).unwrap_err(), expected);
            assert_eq!(quote_exact_in_amount(&p, &amount, forward).unwrap_err(), expected);
        }
    }
}

#[test]
fn amount_only_respects_memo_and_budget_errors() {
    let p = pool(false);
    let compare = |n: u32, expected: Option<&str>| {
        let amount = Amount(n.into());
        let input = quote_exact_in(&p, &amount, true).map(|s| s.amount_out);
        let output = quote_bank_exact_out(&p, &amount, true).map(|s| s.consumed_in);
        assert_eq!(quote_exact_in_amount(&p, &amount, true), input);
        assert_eq!(quote_exact_out_amount(&p, &amount, true), output);
        for result in [input, output] {
            assert_eq!(result.as_ref().err().map(|e| e.0.as_str()), expected);
        }
    };
    work_budget::with_traversal_deadline(Instant::now() + Duration::from_secs(60), || {
        let (result, usage) = work_budget::with_traversal_budget(0, || {
            compare(100, None);
            assert!(work_budget::charge_traversal().is_err());
            compare(100, Some("TRAVERSAL_BUDGET_EXHAUSTED"));
            compare(101, Some("TRAVERSAL_BUDGET_EXHAUSTED"));
            Ok(())
        })
        .unwrap();
        result.unwrap();
        assert_eq!(usage.consumed, 0);
        assert!(usage.exhausted);
    });
    work_budget::with_traversal_deadline(Instant::now(), || {
        compare(100, Some("BUDGET_EXHAUSTED"));
    });
}
