use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, facts::FactBatch, Pool, Result};

/// Reconcile position changes against the parent when no swap changed the
/// pool's price or tick. A settlement batch may cover several executed blocks.
pub(super) fn check(parent: &[Pool], child: &[Pool], facts: &FactBatch) -> Result<()> {
    facts.validate_singleton_parent_transition(parent, child)?;
    facts.validate_swap_crossings(parent)?;
    xone_protocol_math::v3::validate_swap_event_amounts(parent, facts)?;
    facts.validate_tick_transition(parent, child)?;
    let positions = || {
        facts.blocks.iter().flat_map(|block| {
            block
                .liquidity
                .iter()
                .filter_map(|event| event.concentrated.as_ref().map(|change| (event, change)))
        })
    };
    if positions().next().is_none() {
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
        if let Some(amount) = active.get(id) {
            let prior = before[id];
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
                amount0: Amount::zero(),
                amount1: Amount::zero(),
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
