use serde_json::{json, Value};
use xone_domain::{hash, scope_hash, v2_swap::*, wire_conversion::*, Amount, Pool, Snapshot};
use xone_protocol_math::{exact_out::quote_exact_out, quote_exact_in};
use xone_quote_api::Api;

fn snapshot() -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let block = &mut s.reference.block;
    block.chain_key = "evm:56".into();
    let p: Pool = serde_json::from_value(json!({
        "chain_key": block.chain_key, "protocol":"pancake-v2", "adapter_version":"pancake-v2/core-1",
        "pool_id":"0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae",
        "token0":"0x55d398326f99059ff775485246999027b3197955",
        "token1":"0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c",
        "token_behavior":"standard", "fee_numerator":25, "fee_denominator":10000,
        "reserve0":"1000000", "reserve1":"2000000",
        "v2":{"factory":PANCAKE_FACTORY, "code_sha256":PANCAKE_PAIR_CODE_SHA256,
            "swap":{"raw_balance0":"1000007","raw_balance1":"2000000",
                "block_timestamp_last":block.timestamp_ms / 1000 - 2,
                "price0_cumulative_last":"0","price1_cumulative_last":"0","unlocked":true,
                "factory_code_sha256":PANCAKE_FACTORY_CODE_SHA256,
                "bank_block_number":block.number_or_slot,"bank_block_hash":block.hash,
                "bank_unix_timestamp":block.timestamp_ms / 1000}}
    })).unwrap();
    s.reference.adapter_set_hash = hash(&[&p.adapter_version]).unwrap();
    s.pools = vec![p];
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s
}

fn swap(p: &mut Pool) -> &mut V2SwapState {
    p.v2.as_mut().unwrap().swap.as_mut().unwrap()
}

#[test]
fn quiet_pair_binds_reserves_and_clock_only_for_covered_decoders() {
    use xone_domain::facts::FactBatch;
    use xone_protocol_math::v2_complete::validate_parent_receipts;

    let s = snapshot();
    let mut child = s.clone();
    let block = &mut child.reference.block;
    block.number_or_slot += 1;
    block.timestamp_ms += 1000;
    block.parent_hash = block.hash.clone();
    block.hash = format!("0x{}", "cd".repeat(32));
    let state = swap(&mut child.pools[0]);
    state.bank_block_number = block.number_or_slot;
    state.bank_block_hash = block.hash.clone();
    state.bank_unix_timestamp += 1;
    state.raw_balance0 = Amount(1000010u64.into());
    state.raw_balance1 = Amount(2000010u64.into());
    let mut facts: FactBatch = serde_json::from_value(json!({
        "schema_version":1,"decoder_version":"evm-v2-swap/2+pair-liquidity/1",
        "reverted_blocks":[],"blocks":[{"block":block,"swaps":[],"liquidity":[]}]
    }))
    .unwrap();
    child.validate("chain-parser-go", 1).unwrap();
    facts.validate("BLOCK_COMMIT", &child).unwrap();
    validate_parent_receipts(&s.pools, &child.pools, &facts).unwrap();
    for field in 0..4 {
        let mut bad = child.pools.clone();
        let clock = swap(&mut bad[0]);
        match field {
            0 => clock.block_timestamp_last += 1,
            1 => clock.price0_cumulative_last = Amount(1u64.into()),
            2 => clock.price1_cumulative_last = Amount(1u64.into()),
            _ => bad[0].reserve1 = Amount(2000001u64.into()),
        }
        for decoder in [
            "evm-v2-swap/2+pair-liquidity/1",
            "bsc-pancake-swaps/1+pair-liquidity/1+cl-journal/1",
        ] {
            facts.decoder_version = decoder.into();
            assert_eq!(
                validate_parent_receipts(&s.pools, &bad, &facts)
                    .unwrap_err()
                    .0,
                if field == 3 {
                    "V2_SYNC_RESERVE_MISMATCH"
                } else {
                    "FACT_V2_COMPLETE_POST_CLOCK"
                }
            );
        }
        for decoder in ["evm-v2-swap/2", "uniswap-v2/1+pair-liquidity/1"] {
            facts.decoder_version = decoder.into();
            validate_parent_receipts(&s.pools, &bad, &facts).unwrap();
        }
    }
}

#[test]
fn identity_and_bank_are_bound_across_wire_round_trip() {
    let s = snapshot();
    let decoded = snapshot_from_proto(snapshot_to_proto(&s).unwrap()).unwrap();
    decoded.validate("chain-parser-go", 1).unwrap();
    assert_eq!(hash(&s.pools).unwrap(), hash(&decoded.pools).unwrap());
    for change in [
        ("/chain_key", json!("evm:1")),
        ("/v2/factory", json!(s.pools[0].token0)),
        ("/v2/code_sha256", json!(PAIR_CODE_SHA256)),
        ("/v2/swap/factory_code_sha256", json!(FACTORY_CODE_SHA256)),
        ("/v2/swap/unlocked", json!(false)),
        (
            "/v2/swap/bank_block_hash",
            json!(s.reference.block.parent_hash),
        ),
        ("/v2/swap/bank_block_number", json!(101)),
        ("/v2/swap/bank_unix_timestamp", json!(1)),
        ("/token_behavior", json!("unknown")),
        ("/fee_numerator", json!(30)),
    ] {
        let mut bad = s.clone();
        let mut raw = serde_json::to_value(&bad.pools[0]).unwrap();
        *raw.pointer_mut(change.0).unwrap() = change.1;
        bad.pools[0] = serde_json::from_value(raw).unwrap();
        assert!(bad.validate("chain-parser-go", 1).is_err(), "{}", change.0);
    }
    let mut uni = s.pools[0].clone();
    uni.chain_key = "evm:1".into();
    uni.protocol = PROFILE.into();
    uni.adapter_version = ADAPTER.into();
    uni.fee_numerator = 3;
    uni.fee_denominator = 1000;
    uni.v2.as_mut().unwrap().code_sha256 = PAIR_CODE_SHA256.into();
    assert!(uni.validate().is_err());
}

#[test]
fn complete_swap_advances_balances_clock_and_router_rounding() {
    let mut p = snapshot().pools.remove(0);
    let dx = Amount(10000u64.into());
    let mut next = quote_exact_in(&p, &dx, true).unwrap();
    assert_eq!(
        next.amount_out.to_string(),
        (10000u64 * 9975 * 2000000 / (1000000 * 10000u64 + 10000 * 9975)).to_string()
    );
    assert_eq!(next.next_pool.reserve0.to_string(), "1010007");
    let clock = swap(&mut next.next_pool);
    assert_eq!(clock.block_timestamp_last, clock.bank_unix_timestamp as u32);
    assert_eq!(
        clock.price0_cumulative_last.0,
        num_bigint::BigUint::from(4u8) << 112usize
    );
    let previous = clock.clone();
    let mut reverse = quote_exact_out(&next.next_pool, &dx, false).unwrap();
    let after = swap(&mut reverse.next_pool);
    assert_eq!(
        after.price0_cumulative_last,
        previous.price0_cumulative_last
    );
    assert_eq!(after.raw_balance0.to_string(), "1000007");
    assert_eq!(
        after.raw_balance1.0,
        &previous.raw_balance1.0 + &reverse.amount_in.0
    );
    swap(&mut p).raw_balance0 = Amount::zero();
    assert!(quote_exact_out(&p, &dx, true).is_err());
    assert!(quote_exact_in(&p, &dx, true).is_err());
    p.reserve0 = Amount(399u64.into());
    p.reserve1 = Amount(401u64.into());
    swap(&mut p).raw_balance0 = Amount(399u64.into());
    swap(&mut p).raw_balance1 = Amount(401u64.into());
    // 399 * 10000 / (400 * 9975) divides exactly. The router still adds one.
    assert_eq!(
        quote_exact_out(&p, &Amount(1u64.into()), true)
            .unwrap()
            .amount_in
            .to_string(),
        "2"
    );
}

fn api(s: Snapshot) -> Api {
    api_with_parts(s, 20)
}

fn api_with_parts(s: Snapshot, parts: usize) -> Api {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "pancake-swap-regression".into();
    config.config.chains[0].key = "evm:56".into();
    config.config.routing.max_state_age_ms = 315360000000;
    config.config.routing.split_parts = parts;
    config.config.api.quote_timeout_ms = 30000;
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(s).unwrap();
    api
}

#[tokio::test]
async fn funded_exact_out_requires_complete_pair_and_external_accounts() {
    let mut s = snapshot();
    let funded = api(s.clone());
    s.pools[0].v2.as_mut().unwrap().swap = None;
    let legacy = api(s.clone());
    let p = &s.pools[0];
    let capability = xone_protocol_math::capabilities::describe(p).unwrap();
    assert_eq!(
        capability.exact_out_route_scope.as_deref(),
        Some("WALLET_FREE_SIMPLE_PATH_OR_BSC_SINGLE_FACTORY_COMPLETE_SWAP_PATH")
    );
    assert!(!capability.execution_preparation);
    assert!(xone_routing::exact_out::estimate_only_pool(p));
    assert!(!xone_routing::exact_out::estimate_only_pool(
        &snapshot().pools[0]
    ));
    for (sell, buy, x, y) in [
        (&p.token0, &p.token1, 1000000u64, 2000000u64),
        (&p.token1, &p.token0, 2000000, 1000000),
    ] {
        let mut req: Value = json!({"chainKey":"evm:56","kind":"EXACT_OUT","sellToken":sell,
            "buyToken":buy,"buyAmount":"10000","maxSellAmount":"50000","slippageBps":0,
            "caller":format!("0x{:040x}",51),"recipient":format!("0x{:040x}",52),"verification":"FAST"});
        let q = funded
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            q["requiredSellAmount"],
            (x * 10000 * 10000 / ((y - 10000) * 9975) + 1).to_string()
        );
        assert!(q["planHash"].is_string());
        assert_eq!(
            q["quality"]["pathPolicy"]["pancake-v2"],
            xone_protocol_math::capabilities::PANCAKE_V2_SCOPE
        );
        assert!(legacy
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .is_err());
        req["recipient"] = json!(buy);
        assert!(funded
            .quote_exact_out(serde_json::from_value(req).unwrap())
            .await
            .is_err());
    }
}

fn check_pancake_plan(req: &Value, quote: &Value) {
    use xone_execution_plan::{exact_out::build, Context};
    use xone_optimizer::exact_out::ExactOutAllocation;

    let context = Context {
        chain_key: "evm:56".into(),
        sell_token: req["sellToken"].as_str().unwrap().into(),
        buy_token: req["buyToken"].as_str().unwrap().into(),
        caller: req["caller"].as_str().unwrap().into(),
        recipient: req["recipient"].as_str().unwrap().into(),
        deadline_ms: 1,
        slippage_bps: 0,
    };
    let allocation: ExactOutAllocation = serde_json::from_value(json!({
        "required_input": quote["requiredSellAmount"], "target_output": quote["buyAmount"],
        "input_budget": quote["inputBudget"], "unused_input_budget": quote["unusedInputBudget"],
        "routes": quote["routes"]
    }))
    .unwrap();
    let reference = serde_json::from_value(quote["snapshotRef"].clone()).unwrap();
    let policy = quote["economicPolicyHash"].as_str().unwrap();
    build(&context, &allocation, &reference, policy).unwrap();
    if allocation.routes.len() == 2 {
        let short =
            usize::from(allocation.routes[0].edges.len() > allocation.routes[1].edges.len());
        let long = 1 - short;
        // Keep both legs individually valid while breaking their joint identities.
        let mut bad = allocation.clone();
        let branch_pool = usize::from(context.sell_token < context.buy_token);
        bad.routes[short].edges[branch_pool].pool_id = format!("0x{:040x}", 30);
        assert!(build(&context, &bad, &reference, policy).is_err());
        let mut bad = allocation.clone();
        // One factory cannot register two Pair addresses for A-B.
        bad.routes[short].edges[1 - branch_pool].pool_id = format!("0x{:040x}", 110);
        assert!(build(&context, &bad, &reference, policy).is_err());
        let mut bad = allocation.clone();
        for edge in &mut bad.routes[short].edges {
            edge.protocol = "pancake-v3".into();
        }
        assert!(build(&context, &bad, &reference, policy).is_err());
        let mut bad = allocation.clone();
        let route = &mut bad.routes[short];
        route.tokens[1] = format!("0x{:040x}", 25);
        route.edges[0].to = route.tokens[1].clone();
        assert!(build(&context, &bad, &reference, policy).is_err());
        let mut bad = allocation.clone();
        let route = &mut bad.routes[long];
        route.edges = allocation.routes[short].edges.clone();
        route.tokens = allocation.routes[short].tokens.clone();
        route.amounts.remove(1);
        assert!(build(&context, &bad, &reference, policy).is_err());
    }
    for change in 0..5 {
        let mut bad = allocation.clone();
        let route = &mut bad.routes[0];
        match change {
            0 => route.factory = format!("0x{:040x}", 77),
            1 => route.edges[1].zero_for_one = !route.edges[1].zero_for_one,
            2 => route.edges[1].protocol = "uniswap-v2-complete".into(),
            3 => route.edges[1].pool_id = route.tokens[0].clone(),
            _ => route.edges[1].pool_id = route.edges[0].pool_id.clone(),
        }
        assert!(
            build(&context, &bad, &reference, policy).is_err(),
            "change {change}"
        );
    }
}

#[tokio::test]
async fn complete_pancake_paths_compete_with_direct_quotes_in_both_directions() {
    let mut s = snapshot();
    let first = s.pools[0].clone();
    let mut last = first.clone();
    last.pool_id = "0x1717171717171717171717171717171717171717".into();
    last.token0 = first.token1.clone();
    last.token1 = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeef".into();
    swap(&mut last).raw_balance0 = Amount(1_000_123u64.into());
    s.pools.push(last.clone());
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let path = api(s.clone());
    let mut incomplete = s.clone();
    incomplete.pools[1].v2.as_mut().unwrap().swap = None;
    let incomplete = api(incomplete);
    let mut insolvent = s.clone();
    swap(&mut insolvent.pools[1]).raw_balance0 = Amount::zero();
    let insolvent = api(insolvent);
    let mut direct = first.clone();
    direct.pool_id = "0x1818181818181818181818181818181818181818".into();
    direct.token1 = last.token1.clone();
    s.pools.push(direct);
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let competing = api(s);

    for reverse in [false, true] {
        let (sell, buy, x, y) = if reverse {
            (&last.token1, &first.token0, 2_000_000u64, 1_000_000u64)
        } else {
            (&first.token0, &last.token1, 1_000_000, 2_000_000)
        };
        // The router rounds up each hop from reserves. Pair.swap checks
        // the observed balances separately, including the two donations.
        let required = |out: u64| x * out * 10_000 / ((y - out) * 9_975) + 1;
        let mid = required(1000);
        let input = required(mid);
        let mut req = json!({
            "chainKey":"evm:56", "kind":"EXACT_OUT", "sellToken":sell, "buyToken":buy,
            "buyAmount":"1000", "maxSellAmount":"10000", "slippageBps":0,
            "caller":format!("0x{:040x}",51), "recipient":format!("0x{:040x}",52),
            "verification":"FAST"
        });
        let quote = path
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(quote["requiredSellAmount"], input.to_string());
        assert_eq!(quote["unusedInputBudget"], (10000 - input).to_string());
        assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
        assert_eq!(
            quote["routes"][0]["tokens"],
            json!([sell, first.token1, buy])
        );
        assert_eq!(
            quote["routes"][0]["amounts"],
            json!([input.to_string(), mid.to_string(), "1000"])
        );
        assert_eq!(
            quote["quality"]["pathPolicy"]["pancake-v2"],
            xone_protocol_math::capabilities::PANCAKE_V2_SCOPE
        );
        check_pancake_plan(&req, &quote);

        let best = competing
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            best["requiredSellAmount"],
            input.min(required(1000)).to_string()
        );
        assert_eq!(best["routes"].as_array().unwrap().len(), 1);
        assert_eq!(
            best["routes"][0]["edges"].as_array().unwrap().len(),
            if reverse { 1 } else { 2 }
        );
        for invalid in [&incomplete, &insolvent] {
            assert!(invalid
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .is_err());
        }
        for (field, alias) in [
            ("recipient", first.token1.as_str()),
            ("caller", &last.pool_id),
            ("recipient", PANCAKE_FACTORY),
        ] {
            let mut bad = req.clone();
            bad[field] = json!(alias);
            assert!(path
                .quote_exact_out(serde_json::from_value(bad).unwrap())
                .await
                .is_err());
        }
        req["maxSellAmount"] = json!((input - 1).to_string());
        assert_eq!(
            path.quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .unwrap_err()
                .0,
            "EXACT_OUT_MAX_INPUT"
        );
    }
}

// A-B-D and A-B-C-D share A-B. Dropping A-B leaves two independent paths.
// The first swap on A-B incorporates a token0 donation into the next reserves.
fn split_snapshot(shared: bool) -> Snapshot {
    let mut s = snapshot();
    let template = s.pools.pop().unwrap();
    for (i, (a, b)) in [(10, 20), (20, 40), (20, 30), (30, 40)]
        .into_iter()
        .enumerate()
    {
        if !shared && i == 0 {
            continue;
        }
        let mut pool = template.clone();
        pool.token0 = format!("0x{a:040x}");
        pool.token1 = format!("0x{b:040x}");
        pool.pool_id = format!("0x{:040x}", 100 + i);
        let reserve = if i == 0 { 160u64 } else { 60 };
        pool.reserve0 = Amount(reserve.into());
        pool.reserve1 = pool.reserve0.clone();
        swap(&mut pool).raw_balance0 = Amount((reserve + if i == 0 { 6 } else { 0 }).into());
        swap(&mut pool).raw_balance1 = Amount(reserve.into());
        s.pools.push(pool);
    }
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s
}

// Independent Router.getAmountsIn and Pair balance updates for these four pools.
fn replay_split(legs: &[(bool, u64)], shared: bool, reverse: bool) -> (u64, Vec<Vec<String>>) {
    let mut reserves = [[60u64; 2]; 4];
    reserves[0] = [160; 2];
    let mut balances = reserves;
    balances[0][0] += 6;
    let input = usize::from(reverse);
    let output = 1 - input;
    let mut total = 0;
    let mut amounts = Vec::new();
    for &(long, target) in legs {
        let mut ids = if long { vec![2, 3] } else { vec![1] };
        if shared {
            ids.insert(0, 0);
        }
        if reverse {
            ids.reverse();
        }
        let mut path = vec![target; ids.len() + 1];
        for (i, &id) in ids.iter().enumerate().rev() {
            let out = path[i + 1];
            path[i] =
                reserves[id][input] * out * 10_000 / ((reserves[id][output] - out) * 9975) + 1;
        }
        for (i, id) in ids.into_iter().enumerate() {
            balances[id][input] += path[i];
            balances[id][output] -= path[i + 1];
            reserves[id] = balances[id];
        }
        total += path[0];
        amounts.push(path.iter().map(u64::to_string).collect());
    }
    (total, amounts)
}

#[tokio::test]
async fn pancake_ordered_splits_match_every_integer_partition_and_both_orders() {
    let output = std::env::var_os("XONE_PANCAKE_ORACLE_OUTPUT");
    let mut records = Vec::new();
    for (shared, reverse) in [(true, false), (true, true), (false, false)] {
        let snapshot = split_snapshot(shared);
        let api = api(snapshot.clone());
        let mut best = u64::MAX;
        let mut single = u64::MAX;
        for long in [false, true] {
            single = single.min(replay_split(&[(long, 20)], shared, reverse).0);
            for part in 1..20 {
                best =
                    best.min(replay_split(&[(long, part), (!long, 20 - part)], shared, reverse).0);
            }
        }
        assert!(best < single);
        let start = if shared { 10 } else { 20 };
        let (sell, buy) = if reverse { (40, start) } else { (start, 40) };
        let mut req = json!({
            "chainKey":"evm:56", "kind":"EXACT_OUT",
            "sellToken":format!("0x{sell:040x}"), "buyToken":format!("0x{buy:040x}"),
            "buyAmount":"20", "maxSellAmount":"200", "slippageBps":0,
            "caller":format!("0x{:040x}",51), "recipient":format!("0x{:040x}",52),
            "verification":"FAST"
        });
        let quote = api
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(quote["requiredSellAmount"], best.to_string());
        assert_eq!(quote["unusedInputBudget"], (200 - best).to_string());
        let routes = quote["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        let legs: Vec<(bool, u64)> = routes
            .iter()
            .map(|r| {
                (
                    r["edges"].as_array().unwrap().len() == 2 + usize::from(shared),
                    r["amount_out"].as_str().unwrap().parse().unwrap(),
                )
            })
            .collect();
        assert_ne!(legs[0].0, legs[1].0);
        assert_eq!(legs[0].1 + legs[1].1, 20);
        let (required, amounts) = replay_split(&legs, shared, reverse);
        assert_eq!(required, best);
        for (route, expected) in routes.iter().zip(amounts) {
            assert_eq!(route["amounts"], json!(expected));
        }
        let quality = &quote["quality"];
        assert_eq!(
            quality["pathPolicy"]["pancake-v2"],
            "BSC_ORDERED_SINGLE_FACTORY_COMPLETE_SWAP_PATHS"
        );
        assert_eq!(quality["allocationSearch"]["exhaustiveWithinGrid"], true);
        assert_eq!(quality["retainedAllocationScope"]["maxSplits"], 2);
        assert_eq!(
            quality["singleRouteBaseline"]["selectedRawImprovement"],
            (single - best).to_string()
        );
        if shared {
            check_pancake_plan(&req, &quote);
        }
        if output.is_some() {
            records.push(json!({"snapshot":snapshot,"request":req,"quote":quote,
                                "best":best.to_string(),"actual":required.to_string()}));
        }
        req["maxSellAmount"] = json!((best - 1).to_string());
        assert_eq!(
            api.quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .unwrap_err()
                .0,
            "EXACT_OUT_MAX_INPUT"
        );
    }
    if let Some(path) = output {
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &records).unwrap();
    }
}

#[tokio::test]
async fn pancake_split_fills_a_target_beyond_each_path_capacity() {
    for parts in [20, 60] {
        check_capacity_split(parts).await;
    }
}

async fn check_capacity_split(parts: usize) {
    // Each final Pair holds exactly 60 output atoms, so neither path can fill
    // this alone. B-C-D can supply at most 29 before C's input reaches 60.
    let api = api_with_parts(split_snapshot(false), parts);
    let req = json!({
        "chainKey":"evm:56", "kind":"EXACT_OUT",
        "sellToken":format!("0x{:040x}",20), "buyToken":format!("0x{:040x}",40),
        "buyAmount":"60", "maxSellAmount":"500", "slippageBps":0,
        "caller":format!("0x{:040x}",51), "recipient":format!("0x{:040x}",52),
        "verification":"FAST"
    });
    let quote = api
        .quote_exact_out(serde_json::from_value(req).unwrap())
        .await
        .unwrap();
    assert!(quote["quality"].get("singleRouteBaseline").is_none());
    let routes = quote["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    let mut best_grid = u64::MAX;
    let mut best_atomic = u64::MAX;
    for via in 1..30 {
        let cost = replay_split(&[(true, via), (false, 60 - via)], false, false).0;
        best_atomic = best_atomic.min(cost);
        if via % (60 / parts as u64) == 0 {
            best_grid = best_grid.min(cost);
        }
    }
    let mut bought = 0;
    let mut sold = 0;
    let mut lengths = Vec::new();
    for route in routes {
        let hops = route["edges"].as_array().unwrap().len();
        lengths.push(hops);
        let target = route["amount_out"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let (input, amounts) = replay_split(&[(hops == 2, target)], false, false);
        assert_eq!(route["amounts"], json!(amounts[0]));
        sold += input;
        bought += target;
    }
    lengths.sort_unstable();
    assert_eq!(lengths, [1, 2]);
    assert_eq!(bought, 60);
    eprintln!(
        "Pancake split parts={parts} selected={sold} grid_min={best_grid} atomic_min={best_atomic}"
    );
    assert_eq!(best_atomic, 183);
    if parts == 60 {
        assert_eq!(sold, best_atomic);
        assert_eq!(quote["quality"]["allocationSearch"]["splitParts"], 60);
        assert_eq!(
            quote["quality"]["allocationSearch"]["exhaustiveWithinGrid"],
            true
        );
    }
    assert!((best_atomic..=best_grid).contains(&sold));
    assert_eq!(quote["requiredSellAmount"], sold.to_string());
    assert_eq!(quote["unusedInputBudget"], (500 - sold).to_string());
}
