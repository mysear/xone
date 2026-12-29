use std::time::{Duration, Instant};

use num_bigint::BigUint;
use xone_domain::{v2_swap, Amount, Pool};
use xone_optimizer::{
    exact_out::optimize_with_refinement_cutoff as optimize_exact_out,
    optimize_with_refinement_cutoff as optimize_exact_in, ExactInCandidates, OptimizationExecution,
    OptimizationLimits,
};
use xone_routing::{
    exact_out, search_with_refinement_cutoff, Budget, Graph, SearchExecution, SplitRefinement,
};

const TOKENS: [&str; 3] = [
    "0x0000000000000000000000000000000000000001",
    "0x0000000000000000000000000000000000000002",
    "0x0000000000000000000000000000000000000003",
];
const A: &str = TOKENS[0];
const B: &str = TOKENS[1];

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn range(&mut self, low: u64, high: u64) -> u64 {
        low + self.next() % (high - low)
    }

    fn log_amount(&mut self, low: u64, high: u64) -> u64 {
        let exponent = self.range(low, high);
        (1u64 << exponent) + self.next() % (1u64 << exponent)
    }
}

fn v2_pool(
    id: u32,
    token0: &str,
    token1: &str,
    reserves: [BigUint; 2],
    balances: [BigUint; 2],
) -> Pool {
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337", "pool_id":format!("0x{id:040x}"),
        "protocol":v2_swap::PROFILE, "adapter_version":v2_swap::ADAPTER,
        "token0":token0, "token1":token1,
        "reserve0":reserves[0].to_string(), "reserve1":reserves[1].to_string(),
        "fee_numerator":3, "fee_denominator":1000, "token_behavior":"standard",
        "v2":{"factory":"0x00000000000000000000000000000000000000fa",
          "code_sha256":v2_swap::PAIR_CODE_SHA256,
          "swap":{"raw_balance0":balances[0].to_string(), "raw_balance1":balances[1].to_string(),
            "block_timestamp_last":999, "price0_cumulative_last":"0",
            "price1_cumulative_last":"0", "unlocked":true,
            "factory_code_sha256":v2_swap::FACTORY_CODE_SHA256,
            "bank_block_number":1, "bank_block_hash":format!("0x{:064x}",1),
            "bank_unix_timestamp":1000}}}))
    .unwrap()
}

fn v3_pool(id: u32) -> Pool {
    let all: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-quotes.json")).unwrap();
    let mut pool: Pool = serde_json::from_value(
        all["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == "case-0-false-30000000")
            .unwrap()["pool"]
            .clone(),
    )
    .unwrap();
    pool.pool_id = format!("0x{id:040x}");
    pool.token0 = A.into();
    pool.token1 = B.into();
    let core = pool.v3.as_mut().unwrap();
    core.max_steps = 512;
    core.liquidity.0 *= 35u8;
    for tick in &mut core.ticks {
        tick.liquidity_gross.0 *= 35u8;
        tick.liquidity_net = (tick.liquidity_net.parse::<i128>().unwrap() * 35).to_string();
    }
    pool
}

fn trident_pool(id: u32) -> Pool {
    let address = |n: u32| format!("0x{n:040x}");
    let token = |n: u32| {
        serde_json::json!({
            "token_code_sha256": format!("{n:064x}"), "reserve_shares":"1000000",
            "balance_shares":"1000000", "elastic":"6000000", "base":"3000000",
            "liquid_balance":"3000000", "price_cumulative_last":"0"
        })
    };
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337", "pool_id":address(id),
        "protocol":xone_domain::trident::PROFILE, "adapter_version":xone_domain::trident::ADAPTER,
        "token0":A, "token1":B, "reserve0":"0", "reserve1":"0",
        "fee_numerator":30, "fee_denominator":10000, "token_behavior":"standard",
        "trident_constant_product": {
            "pool_code_sha256":format!("{id:064x}"),
            "factory":{"address":address(id + 100),"code_sha256":format!("{:064x}",id + 100)},
            "master_deployer":{"address":address(id + 101),"code_sha256":format!("{:064x}",id + 101)},
            "bento_box":{"address":address(900),"code_sha256":format!("{:064x}",900)},
            "tokens":[token(31), token(32)], "fee":30, "twap":false,
            "block_timestamp_last":0, "block_hash":format!("0x{:064x}",1), "timestamp_ms":1000
        }
    })).unwrap()
}

fn capdiff_case(case: u64) -> (Vec<Pool>, Amount) {
    let cap = (BigUint::from(1u8) << 112usize) - 1u8;
    let mut rng = Rng(case * 7919 + 13);
    let pool_count = rng.range(2, 6);
    let mut pools = Vec::new();
    for i in 0..pool_count {
        let pair = match rng.range(0, if i < 2 { 1 } else { 4 }) {
            0 | 3 => (0, 1),
            1 => (0, 2),
            _ => (1, 2),
        };
        let mut reserves = [
            BigUint::from(rng.log_amount(4, 24)),
            BigUint::from(rng.log_amount(4, 24)),
        ];
        let mut balances = reserves.clone();
        match rng.range(0, 8) {
            0 => {
                let side = rng.range(0, 2) as usize;
                let room = BigUint::from(rng.log_amount(1, 16));
                reserves[side] = &cap - &room;
                balances[side] = reserves[side].clone();
            }
            1 => {
                let side = rng.range(0, 2) as usize;
                balances[side] = &reserves[side] + rng.range(1, 20);
            }
            2 => {
                let side = rng.range(0, 2) as usize;
                let delta = rng.range(1, 8);
                if reserves[side] > BigUint::from(delta + 1) {
                    balances[side] = &reserves[side] - delta;
                }
            }
            _ => {}
        }
        pools.push(v2_pool(
            1000 + i as u32,
            TOKENS[pair.0],
            TOKENS[pair.1],
            reserves,
            balances,
        ));
    }
    let amount: Amount = rng.log_amount(2, 22).to_string().parse().unwrap();
    (pools, amount)
}

fn quote_in(pool: &Pool, amount: &Amount) -> Option<Amount> {
    let quote = xone_protocol_math::v2_complete::quote_exact_in(pool, amount, true).ok()?;
    Some(quote.amount_out)
}

fn mixed_quote_in(pool: &Pool, amount: &Amount) -> Option<Amount> {
    let quote = match pool.protocol.as_str() {
        xone_domain::v2_swap::PROFILE => {
            xone_protocol_math::v2_complete::quote_exact_in(pool, amount, true)
        }
        "uniswap-v3" | "pancake-v3" => xone_protocol_math::v3::quote_exact_in(pool, amount, true),
        xone_domain::trident::PROFILE => {
            xone_protocol_math::trident_constant_product::quote_pool(pool, amount, true, false)
        }
        _ => return None,
    }
    .ok()?;
    Some(quote.amount_out)
}

fn budget() -> Budget {
    Budget {
        max_hops: 2,
        max_candidates: 8,
        max_expansions: 256,
        split_parts: 4,
    }
}

fn limits() -> OptimizationLimits {
    OptimizationLimits {
        parts: 4,
        max_splits: 3,
        max_evaluations: 256,
    }
}

fn execution() -> SearchExecution<'static> {
    SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: None,
    }
}

fn cutoff() -> Instant {
    Instant::now() + Duration::from_secs(30)
}

fn exact_in_result(pools: &[Pool], amount: &Amount) -> Option<Amount> {
    let graph = Graph::build(pools).ok()?;
    let search = search_with_refinement_cutoff(
        &graph,
        pools,
        (A, B),
        amount,
        budget(),
        execution(),
        SplitRefinement {
            cutoff: cutoff(),
            max_splits: 3,
        },
    )
    .ok()?;
    optimize_exact_in(
        pools,
        ExactInCandidates::from_search(&search),
        amount,
        &Amount::zero(),
        limits(),
        OptimizationExecution {
            budget: None,
            funds: None,
        },
        cutoff(),
    )
    .ok()
    .map(|result| result.allocation.gross_buy_amount)
}

fn exact_out_result(pools: &[Pool], target: &Amount, max_input: &Amount) -> Option<Amount> {
    let graph = Graph::build(pools).ok()?;
    let search = exact_out::search_with_refinement_cutoff(
        &graph,
        pools,
        (A, B),
        (target, max_input),
        budget(),
        execution(),
        SplitRefinement {
            cutoff: cutoff(),
            max_splits: 3,
        },
    )
    .ok()?;
    optimize_exact_out(
        pools,
        &search.candidates,
        target,
        max_input,
        limits(),
        OptimizationExecution {
            budget: None,
            funds: None,
        },
        cutoff(),
    )
    .ok()
    .map(|result| result.allocation.required_input)
}

fn baseline_rows() -> Vec<(&'static str, u64, Option<Amount>)> {
    include_str!("capacity_baseline.txt")
        .lines()
        .map(|line| {
            let mut fields = line.split_whitespace();
            let mode = fields.next().unwrap();
            let case = fields.next().unwrap().parse().unwrap();
            let _anomalies = fields.next().unwrap();
            let result = fields.next().unwrap();
            let expected = result.parse().ok();
            (mode, case, expected)
        })
        .collect()
}

#[test]
fn capdiff_fixture_is_no_worse_than_main_and_keeps_all_improvements() {
    let mut exact_in_improved = 0usize;
    let mut exact_out_improved = 0usize;
    let mut new_found = 0usize;
    let mut same = 0usize;
    for (mode, case, expected) in baseline_rows() {
        let (pools, amount) = capdiff_case(case);
        let actual = if mode == "in" {
            exact_in_result(&pools, &amount)
        } else {
            exact_out_result(
                &pools,
                &amount,
                &((BigUint::from(1u8) << 60usize).to_string().parse().unwrap()),
            )
        };
        match (expected, actual) {
            (Some(old), Some(new)) if mode == "in" => {
                assert!(new >= old, "ExactIn regressed in case {case}");
                if new > old {
                    exact_in_improved += 1;
                } else {
                    same += 1;
                }
            }
            (Some(old), Some(new)) => {
                assert!(new <= old, "ExactOut regressed in case {case}");
                if new < old {
                    exact_out_improved += 1;
                } else {
                    same += 1;
                }
            }
            (None, Some(_)) => new_found += 1,
            (None, None) => same += 1,
            (Some(_), None) => panic!("route lost in {mode} case {case}"),
        }
    }
    eprintln!(
        "capdiff fixture exact-in improved={} exact-out improved={} new-found={} same={}",
        exact_in_improved, exact_out_improved, new_found, same
    );
    assert!(exact_in_improved + exact_out_improved >= 40);
    assert!(new_found >= 3);
}

fn exhaustive_direct_in(pools: &[Pool], amount: u64) -> Amount {
    let mut best = Amount::zero();
    for first in 0..=amount {
        for second in 0..=amount - first {
            let parts = [first, second, amount - first - second];
            let mut total = Amount::zero();
            for (pool, part) in pools.iter().zip(parts) {
                let out = quote_in(pool, &part.to_string().parse().unwrap()).unwrap_or_default();
                total = Amount(&total.0 + &out.0);
            }
            if total > best {
                best = total;
            }
        }
    }
    best
}

fn exhaustive_direct_out(pools: &[Pool], target: u64, max_input: u64) -> Option<Amount> {
    let target: Amount = target.to_string().parse().unwrap();
    let mut best = None;
    for first in 0..=max_input {
        for second in 0..=max_input - first {
            for third in 0..=max_input - first - second {
                let parts = [first, second, third];
                let mut output = Amount::zero();
                for (pool, part) in pools.iter().zip(parts) {
                    let out =
                        quote_in(pool, &part.to_string().parse().unwrap()).unwrap_or_default();
                    output = Amount(&output.0 + &out.0);
                }
                if output >= target {
                    let input: Amount = (first + second + third).to_string().parse().unwrap();
                    if best.as_ref().is_none_or(|old: &Amount| input < *old) {
                        best = Some(input);
                    }
                }
            }
        }
    }
    best
}

#[test]
fn small_direct_v2_subsets_match_independent_exhaustive_oracle() {
    let mut in_hits = 0usize;
    let mut out_hits = 0usize;
    for case in 0..8u32 {
        let count = 2 + (case % 2) as usize;
        let mut pools = Vec::new();
        for i in 0..count {
            let reserve = BigUint::from(500u32 + case * 11 + i as u32 * 17);
            pools.push(v2_pool(
                5000 + case * 4 + i as u32,
                A,
                B,
                [reserve.clone(), reserve.clone()],
                [reserve.clone(), reserve],
            ));
        }
        let amount = 8 + (case as u64 % 17);
        let input: Amount = amount.to_string().parse().unwrap();
        let graph = Graph::build(&pools).unwrap();
        let search = search_with_refinement_cutoff(
            &graph,
            &pools,
            (A, B),
            &input,
            Budget {
                max_hops: 1,
                max_candidates: 8,
                max_expansions: 128,
                split_parts: 4,
            },
            execution(),
            SplitRefinement {
                cutoff: cutoff(),
                max_splits: 3,
            },
        )
        .unwrap();
        let result = optimize_exact_in(
            &pools,
            ExactInCandidates::from_search(&search),
            &input,
            &Amount::zero(),
            limits(),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff(),
        )
        .unwrap();
        let oracle = exhaustive_direct_in(&pools, amount);
        assert!(result.allocation.gross_buy_amount <= oracle);
        if result.allocation.gross_buy_amount == oracle {
            in_hits += 1;
        }

        let target: Amount = amount.to_string().parse().unwrap();
        let max_input: Amount = (amount * 2 + 4).to_string().parse().unwrap();
        let search = exact_out::search_with_refinement_cutoff(
            &graph,
            &pools,
            (A, B),
            (&target, &max_input),
            Budget {
                max_hops: 1,
                max_candidates: 8,
                max_expansions: 128,
                split_parts: 4,
            },
            execution(),
            SplitRefinement {
                cutoff: cutoff(),
                max_splits: 3,
            },
        )
        .unwrap();
        let result = optimize_exact_out(
            &pools,
            &search.candidates,
            &target,
            &max_input,
            limits(),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff(),
        )
        .unwrap();
        let oracle = exhaustive_direct_out(&pools, amount, amount * 2 + 4).unwrap();
        assert!(result.allocation.required_input >= oracle);
        if result.allocation.required_input == oracle {
            out_hits += 1;
        }
    }
    eprintln!(
        "small exhaustive exact-in optimal={} exact-out optimal={}",
        in_hits, out_hits
    );
    assert!(in_hits > 0 && out_hits > 0);
}

fn mixed_exhaustive_in(pools: &[Pool], amount: u64) -> Option<Amount> {
    let mut best = None;
    for first in 0..=amount {
        for second in 0..=amount - first {
            let parts = [first, second, amount - first - second];
            let mut output = Amount::zero();
            let mut valid = true;
            for (pool, part) in pools.iter().zip(parts) {
                if let Some(out) = mixed_quote_in(pool, &part.to_string().parse().unwrap()) {
                    output = Amount(&output.0 + &out.0);
                } else if part != 0 {
                    valid = false;
                }
            }
            if valid && best.as_ref().is_none_or(|old: &Amount| output > *old) {
                best = Some(output);
            }
        }
    }
    best
}

fn mixed_exhaustive_out(pools: &[Pool], target: u64, max_input: u64) -> Option<Amount> {
    let target: Amount = target.to_string().parse().unwrap();
    let mut best = None;
    for first in 0..=max_input {
        for second in 0..=max_input - first {
            for third in 0..=max_input - first - second {
                let parts = [first, second, third];
                let mut output = Amount::zero();
                let mut valid = true;
                for (pool, part) in pools.iter().zip(parts) {
                    if let Some(out) = mixed_quote_in(pool, &part.to_string().parse().unwrap()) {
                        output = Amount(&output.0 + &out.0);
                    } else if part != 0 {
                        valid = false;
                    }
                }
                if valid && output >= target {
                    let input: Amount = (first + second + third).to_string().parse().unwrap();
                    if best.as_ref().is_none_or(|old: &Amount| input < *old) {
                        best = Some(input);
                    }
                }
            }
        }
    }
    best
}

#[test]
fn fixed_seed_mixed_v2_v3_trident_never_exceeds_exhaustive_oracle() {
    let mut seed = 0x9e3779b97f4a7c15u64;
    let mut exact_in_hits = 0usize;
    let mut exact_out_hits = 0usize;
    for case in 0..300u32 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let near_width = case % 30 == 0;
        let max_uint112 = (BigUint::from(1u8) << 112usize) - 1u8;
        let reserve0 = if near_width {
            &max_uint112 - 10u8
        } else {
            (80 + seed % 120).into()
        };
        let reserve1 = if near_width {
            max_uint112.clone()
        } else {
            (200 + seed % 80).into()
        };
        let pools = vec![
            v2_pool(
                1000 + case,
                A,
                B,
                [reserve0.clone(), reserve1.clone()],
                [reserve0, reserve1],
            ),
            v3_pool(2000 + case),
            trident_pool(3000 + case),
        ];
        let graph = Graph::build(&pools).unwrap();
        let value = if near_width { 12 } else { 4 + (seed % 5) };
        let amount: Amount = value.to_string().parse().unwrap();
        let search = search_with_refinement_cutoff(
            &graph,
            &pools,
            (A, B),
            &amount,
            Budget {
                max_hops: 1,
                max_candidates: 8,
                max_expansions: 128,
                split_parts: 2,
            },
            execution(),
            SplitRefinement {
                cutoff: cutoff(),
                max_splits: 2,
            },
        )
        .unwrap();
        let result = optimize_exact_in(
            &pools,
            ExactInCandidates::from_search(&search),
            &amount,
            &Amount::zero(),
            limits(),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff(),
        )
        .unwrap();
        let oracle = mixed_exhaustive_in(&pools, value).unwrap();
        assert!(result.allocation.gross_buy_amount <= oracle);
        if result.allocation.gross_buy_amount == oracle {
            exact_in_hits += 1;
        }

        let target: Amount = value.to_string().parse().unwrap();
        let max_input: Amount = "16".parse().unwrap();
        let search = exact_out::search_with_refinement_cutoff(
            &graph,
            &pools,
            (A, B),
            (&target, &max_input),
            Budget {
                max_hops: 1,
                max_candidates: 8,
                max_expansions: 128,
                split_parts: 2,
            },
            execution(),
            SplitRefinement {
                cutoff: cutoff(),
                max_splits: 2,
            },
        )
        .unwrap();
        let result = optimize_exact_out(
            &pools,
            &search.candidates,
            &target,
            &max_input,
            limits(),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff(),
        )
        .unwrap();
        let oracle = mixed_exhaustive_out(&pools, value, 16).unwrap();
        assert!(result.allocation.required_input >= oracle);
        if result.allocation.required_input == oracle {
            exact_out_hits += 1;
        }
    }
    eprintln!(
        "mixed exhaustive exact-in optimal={} exact-out optimal={}",
        exact_in_hits, exact_out_hits
    );
    assert!(exact_in_hits > 0 && exact_out_hits > 0);
}
