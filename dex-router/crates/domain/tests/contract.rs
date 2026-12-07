use xone_domain::*;
#[test]
fn uint256_json_and_wire_boundaries() {
    let max = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
    let a: Amount = serde_json::from_str(&format!("\"{max}\"")).unwrap();
    assert_eq!(a.to_be_bytes().unwrap(), [255; 32]);
    for raw in [
        "123",
        "\"-1\"",
        "\"1.0\"",
        "\"01\"",
        "\"115792089237316195423570985008687907853269984665640564039457584007913129639936\"",
    ] {
        assert!(serde_json::from_str::<Amount>(raw).is_err());
    }
}
#[test]
fn deterministic_hash() {
    assert_eq!(
        hash(&serde_json::json!({"z":"1","a":"2"})).unwrap(),
        hash(&serde_json::json!({"a":"2","z":"1"})).unwrap()
    );
}

#[test]
fn settlement_checks_last_pair_sync_against_committed_reserves() {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = "evm:43114".into();
    snapshot.pools.truncate(1);
    let pool = &mut snapshot.pools[0];
    pool.chain_key = snapshot.reference.block.chain_key.clone();
    pool.token0 = format!("0x{}", "01".repeat(20));
    pool.token1 = format!("0x{}", "02".repeat(20));
    let first = snapshot.reference.block.clone();
    let mut tip = first.clone();
    tip.number_or_slot += 1;
    tip.parent_hash = first.hash.clone();
    tip.hash = format!("0x{}", "cc".repeat(32));
    snapshot.reference.block = tip.clone();
    let sync = |block: &BlockRef, amount0: Amount| facts::LiquidityFact {
        v4_position: None,
        infinity_cl_position: None,
        concentrated: None,
        initialization: None,
        event_id: format!("{}/{}/0/0", block.chain_key, block.hash),
        tx_hash: format!("0x{}", "bb".repeat(32)),
        tx_index: 0,
        log_index: 0,
        pool_id: pool.pool_id.clone(),
        token0: pool.token0.clone(),
        token1: pool.token1.clone(),
        kind: "SYNC".into(),
        sender: String::new(),
        recipient: String::new(),
        amount0,
        amount1: pool.reserve1.clone(),
        amount_unit: "token-atom".into(),
    };
    let mut batch = facts::FactBatch {
        schema_version: 1,
        decoder_version: "avalanche-settled-swaps/1+pair-liquidity/1".into(),
        blocks: vec![
            facts::FactBlock {
                liquidity: vec![sync(&first, "1".parse().unwrap())],
                block: first,
                swaps: vec![],
            },
            facts::FactBlock {
                liquidity: vec![sync(&tip, pool.reserve0.clone())],
                block: tip,
                swaps: vec![],
            },
        ],
        reverted_blocks: vec![],
    };
    batch.validate("BLOCK_COMMIT", &snapshot).unwrap();
    batch.blocks[1].liquidity.clear();
    assert_eq!(
        batch.validate("BLOCK_COMMIT", &snapshot).unwrap_err().0,
        "V2_SYNC_RESERVE_MISMATCH"
    );
}
#[test]
fn cross_language_golden_protobuf_and_snapshot() {
    use prost::Message;
    let gold: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/snapshot-golden.json")).unwrap();
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    assert_eq!(hash(&snapshot).unwrap(), gold["snapshot_sha256"]);
    snapshot.validate("chain-parser-go", 1).unwrap();
    let msg = wire::Amount {
        uint256_be: vec![255; 32],
    };
    let bytes = msg.encode_to_vec();
    assert_eq!(hex::encode(&bytes), gold["protobuf_amount_hex"]);
    let decoded = wire::Amount::decode(bytes.as_slice()).unwrap();
    assert_eq!(
        Amount::from_be_bytes(&decoded.uint256_be)
            .unwrap()
            .to_be_bytes()
            .unwrap(),
        [255; 32]
    );
}
#[test]
fn unchecked_internal_amount_never_panics_wire_encoding() {
    let amount = Amount(num_bigint::BigUint::from(1u64) << 256usize);
    assert!(amount.to_be_bytes().is_err());
    assert!(serde_json::to_string(&amount).is_err());
}

#[test]
fn http_record_checks_legacy_and_native_swap_fact_scopes() {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = "evm:56".into();
    snapshot.pools.truncate(1);
    let pool = &mut snapshot.pools[0];
    pool.chain_key = "evm:56".into();
    pool.protocol = "pancake-v2".into();
    pool.v2 = Some(protocols::V2State {
        factory: format!("0x{}", "12".repeat(20)),
        code_sha256: "ab".repeat(32),
        swap: None,
    });
    let block = &snapshot.reference.block;
    let mut raw = serde_json::json!({
        "reference": snapshot.reference,
        "kind": "BLOCK_COMMIT",
        "record_id": "evm:56/1/2",
        "payload_hash": hash(&snapshot.pools).unwrap(),
        "pools": snapshot.pools,
    });
    let legacy: Record = serde_json::from_value(raw.clone()).unwrap();
    assert!(legacy.normalized_facts.is_none());
    legacy.validate_payload().unwrap();
    assert_eq!(serde_json::to_value(legacy).unwrap(), raw);

    raw["normalized_facts"] = serde_json::json!({
        "schema_version": 1,
        "decoder_version": "evm-v2-swap/2",
        "blocks": [{"block": block, "swaps": [{
            "event_id": format!("evm:56/{}/1/2", block.hash),
            "tx_hash": format!("0x{}", "ad".repeat(32)),
            "tx_index": 1,
            "log_index": 2,
            "pool_id": snapshot.pools[0].pool_id,
            "token0": snapshot.pools[0].token0,
            "token1": snapshot.pools[0].token1,
            "amount0_in": "10",
            "amount1_in": "0",
            "amount0_out": "0",
            "amount1_out": "8"
        }]}],
        "reverted_blocks": []
    });
    let native: Record = serde_json::from_value(raw.clone()).unwrap();
    native.validate_payload().unwrap();
    let facts = native.normalized_facts.as_ref().unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        *facts
    );
    raw["normalized_facts"]["decoder_version"] = "uniswap-v2/1".into();
    assert!(serde_json::from_value::<Record>(raw.clone())
        .unwrap()
        .validate_payload()
        .is_err());

    raw["normalized_facts"]["decoder_version"] = "bsc-pancake-swaps/1".into();
    assert!(serde_json::from_value::<Record>(raw.clone())
        .unwrap()
        .validate_payload()
        .is_err());
    let pool = &mut snapshot.pools[0];
    pool.protocol = "pancake-v3".into();
    pool.v2 = None;
    pool.v3 = Some(
        serde_json::from_value(serde_json::json!({
            "factory": format!("0x{}", "12".repeat(20)),
            "code_sha256": "ab".repeat(32), "sqrt_price_x96": "79228162514264337593543950336",
            "tick": 0, "liquidity": "100", "tick_spacing": 10, "max_steps": 10,
            "tick_words": [{"word_pos": 0, "bitmap": "0"}], "ticks": []
        }))
        .unwrap(),
    );
    raw["payload_hash"] = hash(&snapshot.pools).unwrap().into();
    raw["pools"] = serde_json::to_value(&snapshot.pools).unwrap();
    let record: Record = serde_json::from_value(raw.clone()).unwrap();
    record.validate_payload().unwrap();
    let facts = record.normalized_facts.as_ref().unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        *facts
    );
    raw["normalized_facts"]["decoder_version"] = "evm-v2-swap/2".into();
    assert!(serde_json::from_value::<Record>(raw.clone())
        .unwrap()
        .validate_payload()
        .is_err());

    let mut facts = record.normalized_facts.unwrap();
    facts.decoder_version = "uniswap-v2-v3-swaps/1".into();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());
    snapshot.reference.block.chain_key = "evm:8453".into();
    snapshot.pools[0].chain_key = "evm:8453".into();
    snapshot.pools[0].protocol = "uniswap-v3".into();
    let block = &mut facts.blocks[0];
    block.block = snapshot.reference.block.clone();
    block.swaps[0].event_id = format!("evm:8453/{}/1/2", block.block.hash);
    raw["reference"] = serde_json::to_value(&snapshot.reference).unwrap();
    raw["record_id"] = "evm:8453/1/2".into();
    raw["payload_hash"] = hash(&snapshot.pools).unwrap().into();
    raw["pools"] = serde_json::to_value(&snapshot.pools).unwrap();
    raw["normalized_facts"] = serde_json::to_value(&facts).unwrap();
    serde_json::from_value::<Record>(raw)
        .unwrap()
        .validate_payload()
        .unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        facts
    );
    let v3_state = snapshot.pools[0].v3.take().unwrap();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());

    facts.decoder_version = "op-stack-v2-v3-swaps/1".into();
    snapshot.pools[0].protocol = "aerodrome-v2-volatile".into();
    snapshot.pools[0].stable = Some(
        serde_json::from_value(serde_json::json!({
            "code_sha256":"ab".repeat(32), "rate0":"1", "rate1":"1",
            "amplification":"0", "admin_fee":0, "max_iterations":255
        }))
        .unwrap(),
    );
    facts.validate("BLOCK_COMMIT", &snapshot).unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        facts
    );
    snapshot.pools[0].protocol = "velodrome-v2-volatile".into();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());
    snapshot.reference.block.chain_key = "evm:10".into();
    snapshot.pools[0].chain_key = "evm:10".into();
    let block = &mut facts.blocks[0];
    block.block = snapshot.reference.block.clone();
    block.swaps[0].event_id = format!("evm:10/{}/1/2", block.block.hash);
    facts.validate("BLOCK_COMMIT", &snapshot).unwrap();

    snapshot.pools[0].stable = None;
    snapshot.pools[0].v3 = Some(v3_state);
    snapshot.pools[0].protocol = "aerodrome-slipstream".into();
    facts.decoder_version = "base-slipstream-swaps/1".into();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());
    snapshot.reference.block.chain_key = "evm:8453".into();
    snapshot.pools[0].chain_key = "evm:8453".into();
    let block = &mut facts.blocks[0];
    block.block = snapshot.reference.block.clone();
    block.swaps[0].event_id = format!("evm:8453/{}/1/2", block.block.hash);
    facts.validate("BLOCK_COMMIT", &snapshot).unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        facts
    );
    facts.decoder_version = "op-stack-v2-v3-swaps/1".into();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());

    snapshot.pools[0].v3 = None;
    snapshot.pools[0].protocol = "sushiswap-v2".into();
    snapshot.pools[0].v2 = Some(
        serde_json::from_value(serde_json::json!({
            "factory":"0xc35dadb65012ec5796536bd9864ed8773abc74c4",
            "code_sha256":"fb1fb4a7cf5d2213b95749762d7ab5268880008d5d0bcf1583df2aae021ceed0"
        }))
        .unwrap(),
    );
    facts.decoder_version = "arbitrum-sushiswap-v2-swaps/1".into();
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());
    snapshot.reference.block.chain_key = "evm:42161".into();
    snapshot.pools[0].chain_key = "evm:42161".into();
    let block = &mut facts.blocks[0];
    block.block = snapshot.reference.block.clone();
    block.swaps[0].event_id = format!("evm:42161/{}/1/2", block.block.hash);
    facts.validate("BLOCK_COMMIT", &snapshot).unwrap();
    assert_eq!(
        facts::FactBatch::from_proto(facts.to_proto().unwrap()).unwrap(),
        facts
    );
    snapshot.pools[0].v2.as_mut().unwrap().code_sha256 = "cd".repeat(32);
    assert!(facts.validate("BLOCK_COMMIT", &snapshot).is_err());
}
