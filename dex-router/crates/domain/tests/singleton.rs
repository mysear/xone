use xone_domain::{facts::FactBatch, singleton::SingletonCLState, Pool, Snapshot};
fn pools() -> Vec<Pool> {
    let f: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/singleton-state.json")).unwrap();
    serde_json::from_value(f["pools"].clone()).unwrap()
}
#[test]
fn singleton_key_and_wire_are_independently_typed() {
    for p in pools() {
        p.validate().unwrap();
        let s = p.singleton_cl.unwrap();
        s.validate(&p.protocol, &p.token0, &p.token1).unwrap();
        let back = SingletonCLState::from_proto(s.to_proto().unwrap()).unwrap();
        assert_eq!(s, back)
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
