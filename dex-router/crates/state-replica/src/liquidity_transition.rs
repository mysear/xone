use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, facts::FactBatch, Pool, Result};

/// Reconcile validated receipt facts against the committed parent snapshot.
pub(super) fn check(parent: &[Pool], child: &[Pool], facts: &FactBatch) -> Result<()> {
    xone_protocol_math::v2_complete::validate_parent_receipts(parent, child, facts)?;
    facts.validate_singleton_parent_transition(parent, child)?;
    facts.validate_swap_crossings(parent, child)?;
    xone_protocol_math::v3::validate_receipt_amounts(parent, child, facts)?;
    facts.validate_tick_transition(parent, child)?;
    let positions = || {
        facts.blocks.iter().flat_map(|block| {
            block
                .liquidity
                .iter()
                .filter_map(|event| event.concentrated.as_ref().map(|change| (event, change)))
        })
    };
    if positions().next().is_none() && !child.iter().any(|pool| facts.complete_cl_covers(pool)) {
        return Ok(());
    }
    let mut swapped = facts
        .blocks
        .iter()
        .flat_map(|block| block.swaps.iter().map(|event| event.pool_id.as_str()))
        .collect::<BTreeSet<_>>();
    swapped.extend(facts.blocks.iter().flat_map(|block| {
        block.liquidity.iter().filter_map(|event| {
            event.initialization.as_ref().map(|_| event.pool_id.as_str())
        })
    }));
    let before = parent
        .iter()
        .filter_map(|pool| {
            pool.concentrated_core()
                .map(|state| (pool.pool_id.as_str(), state))
        })
        .collect::<BTreeMap<_, _>>();
    let mut active = BTreeMap::new();
    for (event, change) in positions() {
        let id = event.pool_id.as_str();
        let Some(prior) = before.get(id).filter(|_| !swapped.contains(id)) else {
            continue;
        };
        let value = active
            .entry(id)
            .or_insert_with(|| prior.liquidity.0.clone());
        if !(change.tick_lower..change.tick_upper).contains(&prior.tick) {
            continue;
        }
        if event.kind == "MINT" {
            *value += &change.liquidity.0;
        } else if *value >= change.liquidity.0 {
            *value -= &change.liquidity.0;
        } else {
            return Err(err("V3_PARENT_LIQUIDITY_WIDTH"));
        }
        if value.bits() > 128 {
            return Err(err("V3_PARENT_LIQUIDITY_WIDTH"));
        }
    }
    for pool in child {
        let id = pool.pool_id.as_str();
        if let Some(prior) = before.get(id) {
            let Some(amount) = active.get(id).or_else(|| {
                (!swapped.contains(id) && facts.complete_cl_covers(pool)).then_some(&prior.liquidity.0)
            }) else {
                continue;
            };
            let next = pool
                .concentrated_core()
                .ok_or_else(|| err("V3_PARENT_LIQUIDITY_MISMATCH"))?;
            if next.tick != prior.tick
                || next.sqrt_price_x96 != prior.sqrt_price_x96
                || &next.liquidity.0 != amount
            {
                return Err(err("V3_PARENT_LIQUIDITY_MISMATCH"));
            }
        }
    }
    Ok(())
}

#[test]
fn complete_cl_receipts_bind_quiet_parent_state() {
    use xone_domain::{facts::FactBlock, BlockRef};

    let mut parent: Pool = serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    parent.chain_key = "evm:1".into();
    let parent = [parent];
    let mut facts = FactBatch {
        schema_version: 1,
        decoder_version: "uniswap-v2-v3-swaps/1+cl-journal/1".into(),
        blocks: vec![FactBlock {
            block: BlockRef {
                chain_key: "evm:1".into(),
                number_or_slot: 2,
                timestamp_ms: 1_000,
                hash: format!("0x{}", "1".repeat(64)),
                parent_hash: format!("0x{}", "2".repeat(64)),
            },
            swaps: Vec::new(),
            liquidity: Vec::new(),
        }],
        reverted_blocks: Vec::new(),
    };
    facts = FactBatch::from_proto(facts.to_proto().unwrap()).unwrap();
    let mut child = parent.clone();
    check(&parent, &child, &facts).unwrap();

    child[0].v3.as_mut().unwrap().sqrt_price_x96.0 += 1u8;
    assert_eq!(check(&parent, &child, &facts).unwrap_err().0, "V3_PARENT_LIQUIDITY_MISMATCH");
    child = parent.clone();
    child[0].v3.as_mut().unwrap().ticks[0].liquidity_gross.0 += 1u8;
    assert_eq!(check(&parent, &child, &facts).unwrap_err().0, "V3_PARENT_TICK_LIQUIDITY_MISMATCH");

    facts.decoder_version = "uniswap-v2-v3-swaps/1".into();
    check(&parent, &child, &facts).unwrap();
}

#[test]
fn journal_checks_v2_swap_mint_and_wrapping_price_accumulators() {
    use serde_json::json;
    use xone_domain::Amount;

    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/v2-complete-wire.json"
    ))
    .unwrap();
    let snapshot = &fixture["cases"][0]["snapshot"];
    let mut parent: Pool = serde_json::from_value(snapshot["pools"][0].clone()).unwrap();
    let amount = |n: u32| Amount(n.into());
    let one = amount(1).0;
    parent.reserve0 = amount(1000);
    parent.reserve1 = amount(1000);
    let clock = parent.v2.as_mut().unwrap().swap.as_mut().unwrap();
    clock.block_timestamp_last = u32::MAX;
    clock.price0_cumulative_last = Amount((&one << 256usize) - (&one << 112usize));
    clock.price1_cumulative_last = Amount::zero();

    let mut child = parent.clone();
    child.reserve0 = amount(1200);
    child.reserve1 = amount(1110);
    let clock = child.v2.as_mut().unwrap().swap.as_mut().unwrap();
    clock.block_timestamp_last = 0;
    clock.price0_cumulative_last = Amount::zero();
    clock.price1_cumulative_last = Amount(one << 112usize);

    let mut block = snapshot["reference"]["block"].clone();
    block["timestamp_ms"] = json!((u64::from(u32::MAX) + 1) * 1000);
    let liquidity = |kind, log_index, amount0, amount1| {
        json!({
            "event_id": format!("event-{log_index}"), "tx_hash": "receipt", "tx_index": 0,
            "log_index": log_index, "pool_id": parent.pool_id,
            "token0": parent.token0, "token1": parent.token1,
            "kind": kind, "amount0": amount0, "amount1": amount1, "amount_unit": "RAW"
        })
    };
    let mut facts: FactBatch = serde_json::from_value(json!({
        "schema_version": 1, "decoder_version": "ethereum-uniswap-v2-swap/1+pair-liquidity/1",
        "reverted_blocks": [],
        "blocks": [{
            "block": block,
            "swaps": [{
                "event_id": "event-2", "tx_hash": "receipt", "tx_index": 0, "log_index": 2,
                "pool_id": parent.pool_id, "token0": parent.token0, "token1": parent.token1,
                "amount0_in": "100", "amount1_in": "0", "amount0_out": "0", "amount1_out": "90"
            }],
            "liquidity": [liquidity("SYNC", 1, "1100", "910"),
                liquidity("SYNC", 3, "1200", "1110"), liquidity("MINT", 4, "100", "200")]
        }]
    }))
    .unwrap();
    let prior = std::slice::from_ref(&parent);
    let next = std::slice::from_ref(&child);
    check(prior, next, &facts).unwrap();

    facts.blocks[0].swaps[0].amount0_in = amount(101);
    assert_eq!(
        check(prior, next, &facts).unwrap_err().0,
        "FACT_V2_COMPLETE_SWAP_INPUT"
    );
    facts.blocks[0].swaps[0].amount0_in = amount(100);
    facts.blocks[0].liquidity[2].tx_index = 1;
    assert_eq!(
        check(prior, next, &facts).unwrap_err().0,
        "FACT_V2_COMPLETE_SYNC_REQUIRED"
    );
    facts.blocks[0].liquidity[2].tx_index = 0;
    facts.blocks[0].liquidity[2].amount1 = amount(201);
    assert_eq!(
        check(prior, next, &facts).unwrap_err().0,
        "FACT_V2_COMPLETE_MINT_RESERVES"
    );
    facts.blocks[0].liquidity[2].amount1 = amount(200);
    child
        .v2
        .as_mut()
        .unwrap()
        .swap
        .as_mut()
        .unwrap()
        .block_timestamp_last = 1;
    assert_eq!(
        check(prior, &[child], &facts).unwrap_err().0,
        "FACT_V2_COMPLETE_POST_CLOCK"
    );
}

#[test]
fn journal_checks_v3_amounts_after_applying_earlier_position_facts() {
    use xone_domain::{
        facts::{
            ConcentratedLiquidityChange, ConcentratedSwapState, FactBlock, LiquidityFact, SwapFact,
        },
        Amount, BlockRef,
    };

    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-quotes.json")).unwrap();
    let vectors = fixture["cases"].as_array().unwrap();
    for name in [
        "case-0-true-1",
        "case-0-true-20000000",
        "case-0-false-30000000",
        "case-5-true-1000000",
    ] {
        let vector = vectors.iter().find(|row| row["name"] == name).unwrap();
        let mut parent: Pool = serde_json::from_value(vector["pool"].clone()).unwrap();
        let expected = &vector["expected"];
        let amount = |field: &str| expected[field].as_str().unwrap().parse::<Amount>().unwrap();
        let end = ConcentratedSwapState {
            sqrt_price_x96: amount("sqrt_price_x96"),
            tick: expected["tick"].as_i64().unwrap() as i32,
            liquidity: amount("liquidity"),
        };
        let (input, output) = (amount("consumed_in"), amount("amount_out"));
        let zero_for_one = vector["zero_for_one"].as_bool().unwrap();
        let (amount0_in, amount1_in, amount0_out, amount1_out) = if zero_for_one {
            (input, Amount::zero(), Amount::zero(), output)
        } else {
            (Amount::zero(), input, output, Amount::zero())
        };
        let mut child = parent.clone();
        let next = child.v3.as_mut().unwrap();
        next.sqrt_price_x96 = end.sqrt_price_x96.clone();
        next.liquidity = end.liquidity.clone();
        next.tick = end.tick;
        let mut block = FactBlock {
            block: BlockRef {
                chain_key: parent.chain_key.clone(),
                number_or_slot: 1,
                hash: String::new(),
                parent_hash: String::new(),
                timestamp_ms: 0,
            },
            liquidity: Vec::new(),
            swaps: vec![SwapFact {
                infinity_fee: None,
                concentrated: Some(end),
                lfj_bin_id: None,
                amount_unit: String::new(),
                event_id: String::new(),
                tx_hash: String::new(),
                tx_index: 0,
                log_index: 1,
                pool_id: parent.pool_id.clone(),
                token0: parent.token0.clone(),
                token1: parent.token1.clone(),
                amount0_in,
                amount1_in,
                amount0_out,
                amount1_out,
            }],
        };
        if name == "case-0-true-20000000" {
            // Move the fixture's inner position from the parent to a Mint
            // immediately preceding the swap. The expected trade is identical.
            let core = parent.v3.as_mut().unwrap();
            core.liquidity = Amount(1_000_000_000u64.into());
            core.ticks.retain(|row| row.tick != -120 && row.tick != 120);
            core.tick_words[0].bitmap.0.set_bit(254, false);
            core.tick_words[1].bitmap.0.set_bit(2, false);
            block.liquidity.push(LiquidityFact {
                v4_position: None,
                infinity_cl_position: None,
                initialization: None,
                concentrated: Some(ConcentratedLiquidityChange {
                    owner: parent.token0.clone(),
                    tick_lower: -120,
                    tick_upper: 120,
                    liquidity: Amount(2_000_000_000u64.into()),
                }),
                event_id: String::new(),
                tx_hash: String::new(),
                tx_index: 0,
                log_index: 0,
                pool_id: parent.pool_id.clone(),
                token0: parent.token0.clone(),
                token1: parent.token1.clone(),
                kind: "MINT".into(),
                sender: parent.token0.clone(),
                recipient: String::new(),
                amount0: Amount(11_963_476u64.into()),
                amount1: Amount(11_963_476u64.into()),
                amount_unit: "token-atom".into(),
            });
        }
        let mut facts = FactBatch {
            schema_version: 1,
            decoder_version: "uniswap-v2-v3-swaps/1+cl-liquidity/1+cl-swap-state/1".into(),
            blocks: vec![block],
            reverted_blocks: Vec::new(),
        };
        let parent = [parent];
        let child = [child];
        check(&parent, &child, &facts).unwrap_or_else(|error| panic!("{name}: {error}"));
        if name == "case-0-true-20000000" {
            let mut opening = facts.clone();
            let block = &mut opening.blocks[0];
            let inner = &mut block.liquidity[0];
            inner.log_index = 2;
            let mut outer = inner.clone();
            outer.log_index = 1;
            let change = outer.concentrated.as_mut().unwrap();
            change.tick_lower = -600;
            change.tick_upper = 600;
            change.liquidity = Amount(1_000_000_000u64.into());
            outer.amount0 = Amount(29_553_011u64.into());
            outer.amount1 = outer.amount0.clone();
            let mut init = outer.clone();
            init.log_index = 0;
            init.kind = "INITIALIZE".into();
            init.amount0 = Amount::zero();
            init.amount1 = Amount::zero();
            init.concentrated = None;
            init.initialization = Some(ConcentratedSwapState {
                tick: 0,
                sqrt_price_x96: parent[0].v3.as_ref().unwrap().sqrt_price_x96.clone(),
                liquidity: Amount::zero(),
            });
            block.liquidity.splice(0..0, [init, outer]);
            block.swaps[0].log_index = 3;
            check(&[], &child, &opening).expect("newly initialized pool");
            opening.blocks[0].liquidity[1].amount0.0 -= 1u8;
            assert_eq!(
                check(&[], &child, &opening).unwrap_err().0,
                "V3_POSITION_AMOUNT_MISMATCH"
            );
            opening.blocks[0].liquidity[1].amount0.0 += 1u8;
            opening.blocks[0].swaps[0].amount1_out.0 += 1u8;
            assert_eq!(
                check(&[], &child, &opening).unwrap_err().0,
                "V3_SWAP_STEP_AMOUNT_MISMATCH"
            );
            opening.blocks[0].swaps[0].amount1_out.0 -= 1u8;
            opening.blocks[0].swaps[0]
                .concentrated
                .as_mut()
                .unwrap()
                .liquidity
                .0 += 1u8;
            assert_eq!(
                check(&[], &child, &opening).unwrap_err().0,
                "V3_SWAP_CROSSING_LIQUIDITY_MISMATCH"
            );
        }
        if let Some(mint) = facts.blocks[0].liquidity.first_mut() {
            mint.amount0.0 += 1u8;
            assert_eq!(
                check(&parent, &child, &facts).unwrap_err().0,
                "V3_POSITION_AMOUNT_MISMATCH"
            );
            facts.blocks[0].liquidity[0].amount0.0 -= 1u8;
        }
        let swap = &mut facts.blocks[0].swaps[0];
        if zero_for_one {
            swap.amount1_out.0 += 1u8;
        } else {
            swap.amount0_out.0 += 1u8;
        }
        assert_eq!(
            check(&parent, &child, &facts).unwrap_err().0,
            "V3_SWAP_STEP_AMOUNT_MISMATCH",
            "{name}"
        );
    }
}
