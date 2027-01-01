//! Paired, fixed-seed comparisons against the former settlement implementation.
#[path = "v2_settlement_differential/legacy.rs"]
mod legacy;

use num_bigint::BigUint;
use num_traits::One;
use serde_json::json;
use std::collections::BTreeMap;
use xone_domain::{v2_swap, Amount, Pool, Result};
use xone_protocol_math::{v2_complete, Swap};

fn base_pool(pancake: bool) -> Pool {
    let address = |n: u8| format!("0x{n:040x}");
    let (pair, factory) = if pancake {
        (v2_swap::PANCAKE_PAIR_CODE_SHA256, v2_swap::PANCAKE_FACTORY_CODE_SHA256)
    } else {
        (v2_swap::PAIR_CODE_SHA256, v2_swap::FACTORY_CODE_SHA256)
    };
    serde_json::from_value(json!({
        "chain_key": if pancake { "evm:56" } else { "evm:31337" },
        "protocol": if pancake { "pancake-v2" } else { v2_swap::PROFILE },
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
        Amount(BigUint::from(self.next() | (1 << 32)) << (self.next() % 46))
    }
}

fn fields(swap: Swap) -> (Amount, Amount, Amount, Pool) {
    let Swap {
        amount_out,
        consumed_in,
        remaining_in,
        next_pool,
    } = swap;
    (amount_out, consumed_in, remaining_in, next_pool)
}

#[derive(Default)]
struct Counts {
    success: usize,
    // Bit 0 denotes price0 wrapping, bit 1 denotes price1 wrapping.
    wraps: [usize; 4],
    errors: BTreeMap<String, usize>,
}
impl Counts {
    fn compare(&mut self, index: usize, pool: &Pool, actual: Result<Swap>, expected: Result<Swap>) {
        let expected = expected.map(fields);
        assert_eq!(actual.map(fields), expected, "case {index}");
        match expected {
            Ok((_, _, _, next)) => {
                self.success += 1;
                let before = pool.v2.as_ref().unwrap().swap.as_ref().unwrap();
                let after = next.v2.as_ref().unwrap().swap.as_ref().unwrap();
                let wrap0 = after.price0_cumulative_last < before.price0_cumulative_last;
                let wrap1 = after.price1_cumulative_last < before.price1_cumulative_last;
                self.wraps[usize::from(wrap0) | (usize::from(wrap1) << 1)] += 1;
            }
            Err(error) => *self.errors.entry(error.0).or_default() += 1,
        }
    }

    fn check(&self, mode: &str, specific: &[&str]) {
        assert!(self.success >= 15_000, "successes: {}", self.success);
        let cases = ["neither", "price0 only", "price1 only", "both"];
        for (case, count) in cases.into_iter().zip(self.wraps) {
            println!("{mode} successful swaps wrapping {case}: {count}");
            assert!(count >= 500, "{mode} wrapping {case}: {count}");
        }
        let common = [
            "V2_SWAP_EXECUTION_TIME", "V2_SWAP_RESERVE_WIDTH", "V2_SWAP_RESERVE_OVERFLOW",
            "V2_SWAP_UINT256_OVERFLOW", "V2_SWAP_UINT256_UNDERFLOW", "V2_SWAP_INPUT_REQUIRED",
            "V2_SWAP_INVARIANT", "V2_SWAP_LOCKED", "V2_SWAP_BANK_HASH", "V2_SWAP_BANK_TIME",
            "V2_SWAP_FACTORY_CODE", "V2_SWAP_AMOUNT_WIDTH", "V2_SWAP_PROFILE_MISMATCH",
        ];
        for code in common.iter().chain(specific) {
            assert!(
                self.errors.get(*code).copied().unwrap_or(0) >= 1_000,
                "{code}: {:?}",
                self.errors
            );
        }
        assert_eq!(self.errors.len(), common.len() + specific.len(), "{:?}", self.errors);
    }
}

#[test]
fn compare_complete_swaps_and_errors() {
    let pools = [base_pool(false), base_pool(true)];
    let mut rng = Rng(0x85cf_9a67_2bef_10d3);
    let limit = BigUint::one() << 256usize;
    let mut exact_in = Counts::default();
    let mut exact_out = Counts::default();
    for index in 0..64_000 {
        let mut pool = pools[(rng.next() & 1) as usize].clone();
        let forward = rng.next() & 1 == 0;
        let mut rin = rng.reserve();
        let mut rout = rng.reserve();
        let mut input = Amount(&rin.0 / (3 + rng.next() % 100));
        let mut output = Amount(&rout.0 / (3 + rng.next() % 100));
        let mut raw_in = rin.clone();
        let mut raw_out = rout.clone();
        let bank = 1 + rng.next() % (1 << 34);
        let mut time = bank + if rng.next() & 1 == 0 { 0 } else { 1 + rng.next() % 10_000 };
        let state = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
        state.bank_unix_timestamp = bank;
        state.block_timestamp_last = match rng.next() % 3 {
            0 => time as u32,
            1 => (bank as u32).wrapping_sub(1),
            _ => rng.next() as u32,
        };
        // Cycle all four starting ranges independently of the 32 fault cases.
        let ranges = (index / 32) % 4;
        let cumulative = |near_limit: bool, offset: u64| {
            Amount(if near_limit { &limit - 1u8 - offset } else { BigUint::from(offset) })
        };
        state.price0_cumulative_last = cumulative(ranges & 1 != 0, rng.next());
        state.price1_cumulative_last = cumulative(ranges & 2 != 0, rng.next());

        // Stratify rare failures and combine some faults to check precedence.
        match index % 32 {
            0..=8 => {}
            9 => {
                raw_in.0 += rng.next() % 1_000;
                raw_out.0 += rng.next() % 1_000;
            }
            10 => {
                input = Amount(limit.clone());
                output = input.clone();
            }
            11 => input = Amount(&limit - 1u8),
            12 => rin = Amount(BigUint::one() << 112usize),
            13 => {
                rin = Amount(BigUint::one() << 111usize);
                input = Amount(BigUint::one());
            }
            14 => {
                input = Amount::zero();
                output = Amount::zero();
            }
            15 => rout = Amount::zero(),
            16 => output = rout.clone(),
            17 => raw_out = Amount::zero(),
            18 => raw_in = Amount(&limit - 1u8),
            19 => raw_in = Amount(BigUint::one() << 112usize),
            20 => raw_in = Amount::zero(),
            21 => raw_out.0 = &rout.0 * 3u8 / 4u8,
            22 => time = rng.next() % bank,
            23 => time = u64::MAX,
            24 => {
                state.unlocked = false;
                time = 0;
                input = Amount::zero();
            }
            25 => state.bank_block_hash.replace_range(2..3, "A"),
            26 => state.bank_unix_timestamp = u64::MAX,
            27 => state.factory_code_sha256.clear(),
            28 => {
                raw_in = Amount(limit.clone());
                state.unlocked = false;
            }
            29 => {
                time = 0;
                input = Amount::zero();
                output = Amount::zero();
            }
            30 => raw_in = Amount(BigUint::one() << 248usize),
            _ => {}
        }
        if forward {
            (state.raw_balance0, state.raw_balance1) = (raw_in, raw_out);
            (pool.reserve0, pool.reserve1) = (rin, rout);
        } else {
            (state.raw_balance0, state.raw_balance1) = (raw_out, raw_in);
            (pool.reserve0, pool.reserve1) = (rout, rin);
        }
        if index % 32 == 31 {
            pool.protocol = "uniswap-v2".into();
        }
        exact_in.compare(
            index,
            &pool,
            v2_complete::quote_exact_in_at(&pool, &input, forward, time),
            legacy::quote_exact_in_at(&pool, &input, forward, time),
        );
        exact_out.compare(
            index,
            &pool,
            v2_complete::quote_exact_out(&pool, &output, forward, time),
            legacy::quote_exact_out(&pool, &output, forward, time),
        );
    }
    exact_in.check("ExactIn", &["V2_SWAP_OUTPUT_REQUIRED", "V2_SWAP_INSUFFICIENT_LIQUIDITY"]);
    exact_out.check("ExactOut", &[
        "EXACT_OUT_ZERO_OUTPUT", "EXACT_OUT_AMOUNT_WIDTH", "EXACT_OUT_LIQUIDITY_BOUND",
        "AMOUNT_OVERFLOW",
    ]);
}

#[test]
fn standalone_entries_validate_source_before_reserves_and_clock() {
    for pancake in [false, true] {
        let mut pool = base_pool(pancake);
        pool.v2.as_mut().unwrap().swap.as_mut().unwrap().unlocked = false;
        let source = pool.v2.as_ref().unwrap().swap.as_ref().unwrap();
        let big = Amount(BigUint::one() << 112usize);
        let zero = Amount::zero();
        for reserves in [[&pool.reserve0, &pool.reserve1], [&big, &pool.reserve1]] {
            let outputs = [&zero, &zero];
            let actual = v2_complete::settle_swap(reserves, source, outputs, reserves, 0);
            assert_eq!(actual, legacy::settle_swap(reserves, source, outputs, reserves, 0));
            assert_eq!(actual.unwrap_err().0, "V2_SWAP_LOCKED");
            let actual = v2_complete::quote_transition(reserves, source, &zero, true, 0);
            assert_eq!(actual, legacy::quote_transition(reserves, source, &zero, true, 0));
            assert_eq!(actual.unwrap_err().0, "V2_SWAP_LOCKED");
        }
    }
}
