use std::time::{Duration, Instant};

use xone_domain::{Amount, Pool};
use xone_routing::{exact_out, Budget, Graph, SearchExecution};

fn trident(id: u8, token0: &str, token1: &str) -> Pool {
    let address = |n: u8| format!("0x{n:040x}");
    let token = |n: u8| {
        serde_json::json!({
            "token_code_sha256": format!("{n:064x}"), "reserve_shares":"1000000",
            "balance_shares":"1000000", "elastic":"6000000", "base":"3000000",
            "liquid_balance": if n == 32 { "0" } else { "3000000" },
            "price_cumulative_last":"0"
        })
    };
    let number = |token: &str, fallback| {
        let digits = token.trim_start_matches("0x");
        let suffix = digits
            .get(digits.len().saturating_sub(2)..)
            .unwrap_or(digits);
        u8::from_str_radix(suffix, 16).unwrap_or(fallback)
    };
    let n0 = number(token0, 31);
    let n1 = number(token1, 32);
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337", "pool_id":address(id),
        "protocol":xone_domain::trident::PROFILE, "adapter_version":xone_domain::trident::ADAPTER,
        "token0":token0, "token1":token1, "reserve0":"0", "reserve1":"0",
        "fee_numerator":30, "fee_denominator":10000, "token_behavior":"standard",
        "trident_constant_product": {
            "pool_code_sha256":format!("{id:064x}"),
            "factory":{"address":address(21),"code_sha256":format!("{:064x}",21)},
            "master_deployer":{"address":address(22),"code_sha256":format!("{:064x}",22)},
            "bento_box":{"address":address(23),"code_sha256":format!("{:064x}",23)},
            "tokens":[token(n0), token(n1)], "fee":30, "twap":false,
            "block_timestamp_last":0, "block_hash":format!("0x{:064x}",1), "timestamp_ms":1000
        }
    }))
    .unwrap()
}

#[test]
fn trident_share_prefix_survives_zero_intermediate_liquid_balance() {
    let first = trident(
        10,
        "0x000000000000000000000000000000000000001f",
        "0x0000000000000000000000000000000000000020",
    );
    let second = trident(
        11,
        "0x000000000000000000000000000000000000001e",
        "0x0000000000000000000000000000000000000020",
    );
    // A lower-id continuation with a different BentoBox competes for the
    // single continuation slot. It must stay behind the same-BentoBox route.
    let mut mismatched = trident(
        9,
        "0x000000000000000000000000000000000000001e",
        "0x0000000000000000000000000000000000000020",
    );
    mismatched
        .trident_constant_product
        .as_mut()
        .unwrap()
        .bento_box
        .address = "0x0000000000000000000000000000000000000024".into();
    let pools = [first, second, mismatched];
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (
            "0x000000000000000000000000000000000000001f",
            "0x000000000000000000000000000000000000001e",
        ),
        &"1000".parse().unwrap(),
        Budget {
            max_hops: 2,
            max_candidates: 4,
            max_expansions: 32,
            split_parts: 1,
        },
        SearchExecution {
            max_pools_per_hop: Some(1),
            control: None,
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    );
    let result = result.expect("Trident share prefix should be retained");
    assert!(result.candidates.iter().any(|candidate| {
        candidate.amount_out == "992".parse().unwrap()
            && candidate
                .edges
                .iter()
                .any(|edge| edge.pool_id.ends_with('b'))
    }));
    assert!(result.candidates.iter().all(|candidate| {
        candidate
            .edges
            .iter()
            .all(|edge| !edge.pool_id.ends_with('9'))
    }));
}

#[test]
fn trident_share_retention_rejects_terminal_intermediate_and_mismatched_bento() {
    let terminal = trident(
        12,
        "0x000000000000000000000000000000000000001f",
        "0x0000000000000000000000000000000000000020",
    );
    let terminal_graph = Graph::build(std::slice::from_ref(&terminal)).unwrap();
    let terminal_result = xone_routing::search_with_refinement_cutoff(
        &terminal_graph,
        std::slice::from_ref(&terminal),
        (
            "0x000000000000000000000000000000000000001f",
            "0x0000000000000000000000000000000000000020",
        ),
        &"1000".parse().unwrap(),
        Budget {
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 16,
            split_parts: 1,
        },
        SearchExecution {
            max_pools_per_hop: Some(8),
            control: None,
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    );
    assert!(terminal_result.map_or(true, |result| result.candidates.is_empty()));

    let first = trident(
        13,
        "0x000000000000000000000000000000000000001f",
        "0x0000000000000000000000000000000000000020",
    );
    let mut second = trident(
        14,
        "0x0000000000000000000000000000000000000020",
        "0x0000000000000000000000000000000000000021",
    );
    second
        .trident_constant_product
        .as_mut()
        .unwrap()
        .bento_box
        .address = "0x0000000000000000000000000000000000000024".into();
    let pools = [first, second];
    let graph = Graph::build(&pools).unwrap();
    let result = xone_routing::search_with_refinement_cutoff(
        &graph,
        &pools,
        (
            "0x000000000000000000000000000000000000001f",
            "0x0000000000000000000000000000000000000021",
        ),
        &"1000".parse().unwrap(),
        Budget {
            max_hops: 2,
            max_candidates: 4,
            max_expansions: 32,
            split_parts: 1,
        },
        SearchExecution {
            max_pools_per_hop: Some(8),
            control: None,
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    );
    assert!(result.map_or(true, |result| result.candidates.is_empty()));
}

#[test]
fn v3_deep_pool_forward_and_reverse_match_main_and_math() {
    let bank: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-quotes.json")).unwrap();
    let fixture = bank["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "case-0-false-30000000")
        .unwrap();
    let mut shallow: Pool = serde_json::from_value(fixture["pool"].clone()).unwrap();
    shallow.v3.as_mut().unwrap().max_steps = 1;
    let mut deep = shallow.clone();
    deep.pool_id = "0x0000000000000000000000000000000000000055".into();
    let core = deep.v3.as_mut().unwrap();
    core.factory = "0x0000000000000000000000000000000000000066".into();
    core.liquidity.0 *= 35u8;
    for tick in &mut core.ticks {
        tick.liquidity_gross.0 *= 35u8;
        tick.liquidity_net = (tick.liquidity_net.parse::<i128>().unwrap() * 35).to_string();
    }
    let pools = [shallow, deep];
    let graph = Graph::build(&pools).unwrap();
    let budget = Budget {
        max_hops: 1,
        max_candidates: 2,
        max_expansions: 64,
        split_parts: 2,
    };
    let cutoff = Instant::now() + Duration::from_secs(30);
    let input: Amount = "640000000".parse().unwrap();
    let max_input: Amount = "650000000".parse().unwrap();
    let forward = (pools[0].token1.as_str(), pools[0].token0.as_str());
    let reverse = (pools[0].token0.as_str(), pools[0].token1.as_str());

    for (sell, buy) in [forward, reverse] {
        let exact_in = xone_routing::search_with_refinement_cutoff(
            &graph,
            &pools,
            (sell, buy),
            &input,
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
            cutoff,
        );
        let exact_out = exact_out::search_with_refinement_cutoff(
            &graph,
            &pools,
            (sell, buy),
            (&input, &max_input),
            budget,
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
            cutoff,
        );
        if (sell, buy) == forward {
            let exact_in = exact_in.expect("forward ExactIn should find the deep pool");
            assert_eq!(exact_in.candidates.len(), 2);
            for candidate in &exact_in.candidates {
                let pool = pools
                    .iter()
                    .find(|pool| pool.pool_id == candidate.edges[0].pool_id)
                    .unwrap();
                let quote = xone_protocol_math::v3::quote_exact_in(
                    pool,
                    &candidate.amount_in,
                    candidate.edges[0].zero_for_one,
                )
                .unwrap();
                assert_eq!(candidate.amount_out, quote.amount_out);
            }
            let exact_out = exact_out.expect("forward ExactOut should find the deep pool");
            assert_eq!(exact_out.candidates.len(), 2);
            for candidate in &exact_out.candidates {
                let pool = pools
                    .iter()
                    .find(|pool| pool.pool_id == candidate.edges[0].pool_id)
                    .unwrap();
                let quote = xone_protocol_math::v3::quote_exact_out(
                    pool,
                    &candidate.output_target(),
                    candidate.edges[0].zero_for_one,
                )
                .unwrap();
                assert_eq!(candidate.amount_in, quote.consumed_in);
                assert_eq!(candidate.output_target(), &candidate.amount_out);
            }
        } else {
            let exact_in = exact_in.expect("reverse ExactIn should match main");
            for candidate in &exact_in.candidates {
                let pool = pools
                    .iter()
                    .find(|pool| pool.pool_id == candidate.edges[0].pool_id)
                    .unwrap();
                let quote = xone_protocol_math::v3::quote_exact_in(
                    pool,
                    &candidate.amount_in,
                    candidate.edges[0].zero_for_one,
                )
                .unwrap();
                assert_eq!(candidate.amount_out, quote.amount_out);
            }
            let exact_out = exact_out.expect("reverse ExactOut should match main");
            for candidate in &exact_out.candidates {
                let pool = pools
                    .iter()
                    .find(|pool| pool.pool_id == candidate.edges[0].pool_id)
                    .unwrap();
                let quote = xone_protocol_math::v3::quote_exact_out(
                    pool,
                    &candidate.output_target(),
                    candidate.edges[0].zero_for_one,
                )
                .unwrap();
                assert_eq!(candidate.amount_in, quote.consumed_in);
            }
        }
    }
}
