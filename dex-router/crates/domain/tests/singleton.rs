use xone_domain::{
    facts::{ConcentratedSwapState, FactBatch, FactBlock, SwapFact},
    singleton::SingletonCLState,
    v3::{sqrt_ratio_at_tick, V3BitmapWord, V3Tick},
    Amount, Pool, Snapshot,
};
fn pools() -> Vec<Pool> {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/singleton-state.json")).unwrap();
    serde_json::from_value(f["pools"].clone()).unwrap()
}
#[test]
fn singleton_key_and_wire_are_independently_typed() {
    for p in pools() {
        p.validate().unwrap();
        let s = p.singleton_cl.as_ref().unwrap();
        s.validate(&p.protocol, &p.token0, &p.token1).unwrap();
        let back = SingletonCLState::from_proto(s.to_proto().unwrap()).unwrap();
        assert_eq!(s, &back)
    }
}
#[test]
fn singleton_cannot_be_relabelled_or_change_accounting() {
    for p in pools() {
        let mut wrong = p.clone();
        wrong.singleton_cl.as_mut().unwrap().hooks = format!("0x{}", "1".repeat(40));
        assert!(wrong.validate().is_err());
        let mut wrong = p.clone();
        wrong.protocol = "uniswap-v3".into();
        assert!(wrong.validate().is_err());
        let mut wrong = p.clone();
        wrong.singleton_cl.as_mut().unwrap().protocol_fee1 = 4001;
        assert!(wrong.validate().is_err());
        let mut wrong = p.clone();
        wrong.singleton_cl.as_mut().unwrap().pool_id = format!("0x{}", "a".repeat(64));
        assert!(wrong.validate().is_err());
        let mut wrong = p.clone();
        wrong.singleton_cl.as_mut().unwrap().core.ticks.pop();
        assert!(wrong.validate().is_err());
    }
}

#[test]
fn singleton_replacement_facts_bind_position_delta_to_snapshot() {
    let pool = pools().remove(0);
    let core = &pool.singleton_cl.as_ref().unwrap().core;
    let block_hash = format!("0x{}", "ab".repeat(32));
    let old_hash = format!("0x{}", "cd".repeat(32));
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = pool.chain_key.clone();
    snapshot.reference.block.hash = block_hash.clone();
    let block = &snapshot.reference.block;
    let mut reverted = block.clone();
    reverted.hash = old_hash;
    let event_id = |index| format!("{}/{}/0/{index}", block.chain_key, block.hash);
    let replacement: FactBatch = serde_json::from_value(serde_json::json!({
        "schema_version": 1,
        "decoder_version": "uniswap-v2/1+singleton-journal/1",
        "blocks": [{
            "block": block,
            "swaps": [{
                "event_id": event_id(1), "tx_hash": block_hash, "tx_index": 0, "log_index": 1,
                "pool_id": pool.pool_id, "token0": pool.token0, "token1": pool.token1,
                "amount0_in": "3", "amount1_in": "0", "amount0_out": "0", "amount1_out": "1",
                "concentrated": {
                    "sqrt_price_x96": core.sqrt_price_x96, "tick": core.tick, "liquidity": core.liquidity
                }
            }],
            "liquidity": [{
                "event_id": event_id(2), "tx_hash": block_hash, "tx_index": 0, "log_index": 2,
                "pool_id": pool.pool_id, "token0": pool.token0, "token1": pool.token1,
                "kind": "MODIFY_LIQUIDITY", "amount_unit": "", "amount0": "0", "amount1": "0",
                "v4_position": {
                    "owner": pool.token0, "salt": block_hash,
                    "tick_lower": -600, "tick_upper": 600, "liquidity_delta": "0"
                }
            }]
        }],
        "reverted_blocks": [reverted]
    })).unwrap();
    snapshot.pools = vec![pool];
    let mut decoded = FactBatch::from_proto(replacement.to_proto().unwrap()).unwrap();
    assert_eq!(decoded, replacement);
    decoded.validate("REORG_COMMIT", &snapshot).unwrap();
    decoded.blocks[0].liquidity[0]
        .v4_position
        .as_mut()
        .unwrap()
        .liquidity_delta = "1".into();
    assert_eq!(
        decoded.validate("REORG_COMMIT", &snapshot).unwrap_err().0,
        "SINGLETON_SNAPSHOT_RECEIPT_MISMATCH"
    );
}

#[test]
fn singleton_parent_scope_checks_first_swap_and_quiet_ticks() {
    let prior_price = Amount(sqrt_ratio_at_tick(0).unwrap());
    let next_price = Amount(sqrt_ratio_at_tick(60).unwrap());
    let mut parent = pools().remove(0);
    let prior = &mut parent.singleton_cl.as_mut().unwrap().core;
    prior.sqrt_price_x96 = prior_price;
    prior.tick = 0;
    prior.liquidity = "100".parse().unwrap();
    prior.tick_words = vec![V3BitmapWord {
        word_pos: 0,
        bitmap: "3".parse().unwrap(),
    }];
    prior.ticks = vec![
        V3Tick {
            tick: 0,
            liquidity_gross: "100".parse().unwrap(),
            liquidity_net: "100".into(),
        },
        V3Tick {
            tick: 60,
            liquidity_gross: "100".parse().unwrap(),
            liquidity_net: "-100".into(),
        },
    ];
    let mut child = parent.clone();
    let next = &mut child.singleton_cl.as_mut().unwrap().core;
    next.sqrt_price_x96 = next_price.clone();
    next.tick = 60;
    next.liquidity = Amount::zero();
    let swap = SwapFact {
        infinity_fee: None,
        lfj_bin_id: None,
        amount_unit: String::new(),
        event_id: String::new(),
        tx_hash: String::new(),
        tx_index: 0,
        log_index: 1,
        pool_id: child.pool_id.clone(),
        token0: child.token0.clone(),
        token1: child.token1.clone(),
        amount0_in: Amount::zero(),
        amount1_in: "1".parse().unwrap(),
        amount0_out: "1".parse().unwrap(),
        amount1_out: Amount::zero(),
        concentrated: Some(ConcentratedSwapState {
            sqrt_price_x96: next_price,
            tick: 60,
            liquidity: Amount::zero(),
        }),
    };
    let baseline: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut batch = FactBatch {
        schema_version: 1,
        decoder_version: "uniswap-v2/1+singleton-journal/2".into(),
        blocks: vec![FactBlock {
            block: baseline.reference.block,
            swaps: vec![swap],
            liquidity: vec![],
        }],
        reverted_blocks: vec![],
    };
    let verify = |batch: &FactBatch, child: &Pool| {
        batch.validate_singleton_parent_transition(
            std::slice::from_ref(&parent),
            std::slice::from_ref(child),
        )
    };
    verify(&batch, &child).unwrap();
    let changed: Amount = "1".parse().unwrap();
    batch.blocks[0].swaps[0]
        .concentrated
        .as_mut()
        .unwrap()
        .liquidity = changed.clone();
    child.singleton_cl.as_mut().unwrap().core.liquidity = changed;
    assert_eq!(
        verify(&batch, &child).unwrap_err().0,
        "SINGLETON_SWAP_CROSSING_LIQUIDITY_MISMATCH"
    );

    batch.blocks[0].swaps.clear();
    let mut quiet = parent.clone();
    quiet.singleton_cl.as_mut().unwrap().core.ticks[1].liquidity_gross = "101".parse().unwrap();
    assert_eq!(
        verify(&batch, &quiet).unwrap_err().0,
        "SINGLETON_SNAPSHOT_TICK_MISMATCH"
    );
    batch.decoder_version = "uniswap-v2/1+singleton-journal/1".into();
    verify(&batch, &quiet).unwrap();
}
