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
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "pancake-swap-regression".into();
    config.config.chains[0].key = "evm:56".into();
    config.config.routing.max_state_age_ms = 315360000000;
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
        Some("WALLET_FREE_SIMPLE_PATH_OR_BSC_SINGLE_POOL_COMPLETE_SWAP")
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
