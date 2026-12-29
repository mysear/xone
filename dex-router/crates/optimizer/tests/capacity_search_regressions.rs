use std::time::{Duration, Instant};

use num_bigint::BigUint;
use num_traits::One;
use xone_domain::{v2_swap, Amount, Pool};
use xone_optimizer::{
    exact_out::optimize_with_refinement_cutoff as optimize_exact_out,
    optimize_with_refinement_cutoff as optimize_exact_in, ExactInCandidates, OptimizationExecution,
    OptimizationLimits,
};
use xone_routing::{
    exact_out, search_with_refinement_cutoff, Budget, Graph, SearchExecution, SplitRefinement,
};

const SELL: &str = "0x0000000000000000000000000000000000000001";
const BUY: &str = "0x0000000000000000000000000000000000000002";

fn v2(id: u8, reserve0: &str, reserve1: &str, balance0: Option<&str>) -> Pool {
    let balance0 = balance0.unwrap_or(reserve0);
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337", "pool_id":format!("0x{id:040x}"),
        "protocol":v2_swap::PROFILE, "adapter_version":v2_swap::ADAPTER,
        "token0":SELL, "token1":BUY, "reserve0":reserve0, "reserve1":reserve1,
        "fee_numerator":3, "fee_denominator":1000, "token_behavior":"standard",
        "v2":{"factory":"0x00000000000000000000000000000000000000fa",
          "code_sha256":v2_swap::PAIR_CODE_SHA256,
          "swap":{"raw_balance0":balance0, "raw_balance1":reserve1,
            "block_timestamp_last":999, "price0_cumulative_last":"0",
            "price1_cumulative_last":"0", "unlocked":true,
            "factory_code_sha256":v2_swap::FACTORY_CODE_SHA256,
            "bank_block_number":1, "bank_block_hash":format!("0x{:064x}",1),
            "bank_unix_timestamp":1000}}}))
    .unwrap()
}

fn budget() -> Budget {
    Budget {
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 64,
        split_parts: 2,
    }
}

fn refinement() -> SplitRefinement {
    SplitRefinement {
        cutoff: Instant::now() + Duration::from_secs(10),
        max_splits: 2,
    }
}

fn limits() -> OptimizationLimits {
    OptimizationLimits {
        parts: 2,
        max_splits: 2,
        max_evaluations: 64,
    }
}

#[test]
fn exact_in_search_and_optimizer_recover_uint112_capacity_split() {
    let max = (BigUint::one() << 112usize) - 1u8;
    let reserve = (&max - 10u8).to_string();
    let pools = vec![
        v2(1, &reserve, &max.to_string(), None),
        v2(2, &reserve, &max.to_string(), None),
    ];
    let graph = Graph::build(&pools).unwrap();
    let input: Amount = "20".parse().unwrap();
    let search = search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &input,
        budget(),
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
        refinement(),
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
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.allocation.gross_buy_amount.to_string(), "18");
    assert_eq!(result.allocation.routes.len(), 2);
}

#[test]
fn exact_in_search_and_optimizer_retry_non_monotone_balance_invariant_on_grid() {
    let pools = vec![v2(3, "13", "10", Some("12")), v2(4, "13", "10", Some("12"))];
    let graph = Graph::build(&pools).unwrap();
    let input: Amount = "20".parse().unwrap();
    let search = search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        &input,
        budget(),
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
        refinement(),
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
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.allocation.gross_buy_amount.to_string(), "8");
    assert_eq!(result.allocation.routes.len(), 2);
}

#[test]
fn exact_out_search_and_optimizer_keep_small_pool_complementary_capacity() {
    let pools = vec![v2(5, "1", "4", None), v2(6, "1", "7", None)];
    let graph = Graph::build(&pools).unwrap();
    let target: Amount = "9".parse().unwrap();
    let max_input: Amount = "20".parse().unwrap();
    let search = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (SELL, BUY),
        (&target, &max_input),
        budget(),
        SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        },
        refinement(),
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
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert_eq!(result.allocation.required_input.to_string(), "11");
    assert_eq!(result.allocation.routes.len(), 2);
}
