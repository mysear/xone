use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use xone_domain::*;
use xone_kafka_transport::*;

#[derive(Clone, Debug, Deserialize, Serialize)]
struct CompatVector {
    kind: String,
    wire_base64: Vec<String>,
    expected: Unit,
}

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let n = ((chunk[0] as u32) << 16)
            | ((chunk.get(1).copied().unwrap_or(0) as u32) << 8)
            | chunk.get(2).copied().unwrap_or(0) as u32;
        out.push(B64[(n >> 18 & 63) as usize] as char);
        out.push(B64[(n >> 12 & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            B64[(n >> 6 & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            B64[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn base64_decode(s: &str) -> Vec<u8> {
    let value = |c: u8| -> u32 { B64.iter().position(|v| *v == c).unwrap() as u32 };
    let mut out = Vec::new();
    for chunk in s.as_bytes().chunks(4) {
        let a = value(chunk[0]);
        let b = value(chunk[1]);
        out.push(((a << 2) | (b >> 4)) as u8);
        if chunk.get(2).copied() != Some(b'=') {
            let c = value(chunk[2]);
            out.push(((b << 4) | (c >> 2)) as u8);
            if chunk.get(3).copied() != Some(b'=') {
                out.push(((c << 6) | value(chunk[3])) as u8);
            }
        }
    }
    out
}

fn next_random(seed: &mut u64) -> usize {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    *seed as usize
}

fn random_hex(seed: &mut u64, bytes: usize) -> String {
    let mut out = String::with_capacity(bytes * 2);
    for i in 0..bytes {
        let mut b = next_random(seed) as u8;
        if i == 0 && b == 0 {
            b = 1;
        }
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn random_address(seed: &mut u64) -> String {
    format!("0x{}", random_hex(seed, 20))
}

fn random_amount(seed: &mut u64, bits: usize) -> String {
    if bits >= 200 && (next_random(seed) >> 32) % 4 == 0 {
        return "115792089237316195423570985008687907853269984665640564039457584007913129639935"
            .into();
    }
    if (next_random(seed) >> 32) % 8 == 0 {
        return "0".into();
    }
    let mask = if bits >= 112 {
        (1u128 << 112) - 1
    } else {
        (1u128 << bits) - 1
    };
    let value = ((next_random(seed) as u128) << 64) | next_random(seed) as u128;
    (1 + (value & mask)).to_string()
}

fn random_pool(seed: &mut u64, block: &BlockRef, v3: bool, spacing_hint: usize) -> Pool {
    let mut token0 = random_address(seed);
    let mut token1 = random_address(seed);
    if token1 < token0 {
        std::mem::swap(&mut token0, &mut token1);
    }
    let pool_id = random_address(seed);
    if v3 {
        let spacings = [1i32, 10, 60, 200];
        let spacing = spacings[spacing_hint % spacings.len()];
        let tick_target = 2 + next_random(seed) % 7;
        let mut qs = Vec::<i64>::new();
        while qs.len() < tick_target {
            let q = (next_random(seed) % 1001) as i64 - 500;
            if !qs.contains(&q) {
                qs.push(q);
            }
        }
        qs.sort_unstable();
        let mut gross = std::collections::BTreeMap::<i64, u128>::new();
        let mut net = std::collections::BTreeMap::<i64, i128>::new();
        for pair in qs.windows(2) {
            let l = pair[0];
            let u = pair[1];
            let liq = if next_random(seed) % 16 == 0 {
                1u128 << 100
            } else {
                1 + ((next_random(seed) as u128) << 32 | next_random(seed) as u128) % (1u128 << 100)
            };
            *gross.entry(l).or_default() += liq;
            *gross.entry(u).or_default() += liq;
            *net.entry(l).or_default() += liq as i128;
            *net.entry(u).or_default() -= liq as i128;
        }
        let tick_qs: Vec<i64> = gross.keys().copied().collect();
        let lo = *tick_qs.first().unwrap();
        let hi = *tick_qs.last().unwrap();
        let current = match spacing_hint % 4 {
            0 => lo * spacing as i64 - 1,
            1 => hi * spacing as i64 + 1,
            2 => tick_qs[next_random(seed) as usize % tick_qs.len()] * spacing as i64,
            _ => ((lo + hi) / 2) * spacing as i64,
        }
        .clamp(-887272, 887271) as i32;
        let price = xone_domain::v3::sqrt_ratio_at_tick(current)
            .unwrap()
            .to_string();
        let mut active: i128 = 0;
        let mut ticks = Vec::new();
        let mut words = std::collections::BTreeMap::<i32, Amount>::new();
        for q in &tick_qs {
            let t = (*q * spacing as i64) as i32;
            if t <= current {
                active += net[q];
            }
            let w = (*q).div_euclid(256) as i32;
            let bit = (*q).rem_euclid(256) as u64;
            words
                .entry(w)
                .or_insert_with(|| Amount::from_str("0").unwrap())
                .0
                .set_bit(bit, true);
            ticks.push(json!({"tick":t,"liquidity_gross":gross[q].to_string(),"liquidity_net":net[q].to_string()}));
        }
        let minw = tick_qs[0].div_euclid(256) as i32;
        let maxw = tick_qs.last().unwrap().div_euclid(256) as i32;
        let tick_words = (minw..=maxw).map(|w| json!({"word_pos":w,"bitmap":words.get(&w).map(|v|v.to_string()).unwrap_or_else(||"0".into())})).collect::<Vec<_>>();
        let fee = match spacing {
            1 => 500,
            10 | 60 => 3000,
            _ => 10000,
        };
        return serde_json::from_value(json!({"chain_key":block.chain_key,"pool_id":pool_id,"protocol":"uniswap-v3","token0":token0,"token1":token1,"reserve0":"0","reserve1":"0","fee_numerator":fee,"fee_denominator":1000000,"adapter_version":"uniswap-v3/core-1","token_behavior":"standard","v3":{"sqrt_price_x96":price,"tick":current,"liquidity":active.max(0).to_string(),"tick_spacing":spacing,"factory":random_address(seed),"code_sha256":random_hex(seed,32),"max_steps":512,"tick_words":tick_words,"ticks":ticks}})).unwrap();
    }
    let mut r0 = random_amount(seed, 112);
    let mut r1 = random_amount(seed, 112);
    if r0 == "0" {
        r0 = "1".into();
    }
    if r1 == "0" {
        r1 = "1".into();
    }
    let ts = block.timestamp_ms / 1000;
    serde_json::from_value(json!({"chain_key":block.chain_key,"pool_id":pool_id,"protocol":"uniswap-v2-complete","token0":token0,"token1":token1,"reserve0":r0,"reserve1":r1,"fee_numerator":3,"fee_denominator":1000,"adapter_version":"uniswap-v2/core-1.0.1-full-swap-1","token_behavior":"standard","v2":{"factory":"0x1111111111111111111111111111111111111111","code_sha256":"8b5db55fa9ab3b9527508d4abe0b39eb588bf310270c8e04b3f38214e8ba63b4","swap":{"raw_balance0":r0,"raw_balance1":r1,"block_timestamp_last":ts,"price0_cumulative_last":"0","price1_cumulative_last":"0","unlocked":true,"factory_code_sha256":"3abc53f12a9cb8ae37ebfada9efc261c1ab4c2759d161e341a49bf67df3f8321","bank_block_number":block.number_or_slot,"bank_block_hash":block.hash,"bank_unix_timestamp":ts}}})).unwrap()
}

fn case(seq: u64, kind: &str, source_bytes: usize) -> Unit {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.journal_seq = seq;
    snapshot.source = "j".repeat(source_bytes);
    Unit {
        normalized_facts: None,
        kind: kind.to_owned(),
        snapshot,
    }
}

fn decode_wire_vector(vector: &CompatVector) -> Unit {
    let mut assembler = Assembler::new(8 << 20);
    let mut result = None;
    for (i, encoded) in vector.wire_base64.iter().enumerate() {
        let bytes = base64_decode(encoded);
        let frame = decode_frame(&bytes).unwrap_or_else(|e| panic!("wire decode {}: {e:?}", i));
        assert_eq!(encode_frame(&frame).unwrap(), bytes);
        result = assembler.push(frame).unwrap();
    }
    let unit = result.expect("wire vector did not commit");
    assert_eq!(
        serde_json::to_value(&unit).unwrap(),
        serde_json::to_value(&vector.expected).unwrap()
    );
    unit
}

fn assert_fixture_coverage(vectors: &[CompatVector], label: &str) {
    let mut v2_pools = HashSet::new();
    let mut v3_pools = HashSet::new();
    let mut spacings = HashSet::new();
    let mut extra = [false; 3];
    let mut seen = [false; 16];
    for vector in vectors {
        let unit = &vector.expected;
        if unit.snapshot.source.is_empty() {
            seen[12] = true;
        } else {
            seen[13] = true;
        }
        if !unit.snapshot.history_gaps.is_empty() {
            seen[11] = true;
        }
        for pool in &unit.snapshot.pools {
            if pool.v2.is_some() {
                seen[0] = true;
                v2_pools.insert(pool.pool_id.clone());
            }
            if let Some(v3) = &pool.v3 {
                seen[1] = true;
                spacings.insert(v3.tick_spacing);
                if v3.tick < 0 {
                    seen[2] = true;
                }
                for tick in &v3.ticks {
                    if ![-60, 60, -120, 120].contains(&tick.tick) {
                        extra[0] = true;
                    }
                    if tick.liquidity_net.starts_with('-') {
                        seen[4] = true;
                    }
                    if !tick.liquidity_net.starts_with('-') && tick.liquidity_net != "0" {
                        seen[5] = true;
                    }
                }
                v3_pools.insert(pool.pool_id.clone());
            }
        }
        if let Some(facts) = &unit.normalized_facts {
            if !facts.reverted_blocks.is_empty() {
                seen[10] = true;
            }
            for block in &facts.blocks {
                if !block.swaps.is_empty() {
                    seen[6] = true;
                }
                for swap in &block.swaps {
                    for amount in [
                        &swap.amount0_in,
                        &swap.amount1_in,
                        &swap.amount0_out,
                        &swap.amount1_out,
                    ] {
                        if amount.to_string() != "0" && amount.to_string() != "1" {
                            extra[1] = true;
                        }
                        if amount.to_string() == "115792089237316195423570985008687907853269984665640564039457584007913129639935" { seen[14] = true; }
                    }
                }
                for fact in &block.liquidity {
                    if (fact.amount0.to_string() != "0" && fact.amount0.to_string() != "1")
                        || (fact.amount1.to_string() != "0" && fact.amount1.to_string() != "1")
                    {
                        extra[1] = true;
                    }
                    if fact.concentrated.as_ref().is_some_and(|c| {
                        c.liquidity.to_string() == "340282366920938463463374607431768211455"
                    }) {
                        extra[2] = true;
                    }
                    match (
                        v2_pools.contains(&fact.pool_id),
                        v3_pools.contains(&fact.pool_id),
                        fact.kind.as_str(),
                    ) {
                        (_, true, "MINT") => seen[15] = true,
                        (_, true, "BURN") => seen[3] = true,
                        (true, _, "MINT") => seen[7] = true,
                        (true, _, "BURN") => seen[8] = true,
                        (true, _, "SYNC") => seen[9] = true,
                        _ => {}
                    }
                }
            }
        }
    }
    let names = [
        "v2",
        "v3",
        "negative_tick",
        "v3_burn",
        "negative_liquidity_net",
        "positive_liquidity_net",
        "swap",
        "v2_mint",
        "v2_burn",
        "v2_sync",
        "reverted",
        "history_gap",
        "source_empty",
        "source_nonempty",
        "uint256_max",
        "v3_mint",
    ];
    for (name, present) in names.into_iter().zip(seen) {
        assert!(present, "{label} fixture lacks coverage feature {name}");
    }
    assert!(
        spacings.len() >= 2,
        "{label} fixture has fewer than two V3 spacings"
    );
    assert!(extra[0], "{label} fixture lacks a non-±60/±120 tick");
    assert!(extra[1], "{label} fixture lacks a non-0/1 event amount");
    assert!(extra[2], "{label} fixture lacks 2^128-1 liquidity");
}

fn complete(frames: &[Frame]) -> Unit {
    let mut assembler = Assembler::new(8 << 20);
    let mut result = None;
    for frame in frames.iter().cloned() {
        result = assembler.push(frame).unwrap();
    }
    result.unwrap()
}

fn random_unit(seq: u64, kind: &str, seed: &mut u64) -> Unit {
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let mut unit = case(seq, kind, 0);
    let block = BlockRef {
        chain_key: "evm:1".into(),
        number_or_slot: 1000 + (next_random(seed) % 1_000_000) as u64,
        hash: format!("0x{}", random_hex(seed, 32)),
        parent_hash: format!("0x{}", random_hex(seed, 32)),
        timestamp_ms: (1_700_000_000 + (next_random(seed) % 1_000_000) as u64) * 1000,
    };
    let mut count = 1 + next_random(seed) % 4;
    if (kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT") && count < 2 {
        count = 2;
    }
    let mut pools = Vec::new();
    for i in 0..count {
        let mut v3 = next_random(seed) % 2 == 1;
        if (kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT") && i < 2 {
            v3 = i == 1;
        }
        pools.push(random_pool(seed, &block, v3, seq as usize + i as usize));
    }
    let mut versions = pools
        .iter()
        .map(|p| p.adapter_version.clone())
        .collect::<Vec<_>>();
    versions.sort();
    let adapter_set_hash = hash(&versions).unwrap();
    unit.snapshot.reference.block = block;
    unit.snapshot.reference.adapter_set_hash = adapter_set_hash;
    unit.snapshot.reference.scope_hash = scope_hash(&pools).unwrap();
    unit.snapshot.pools = pools;
    unit.snapshot.reference.canonical_epoch = 1 + (next_random(seed) % 100) as u64;
    unit.snapshot.reference.online_generation = 1 + (next_random(seed) % 20) as u64;
    unit.snapshot.reference.writer_epoch = 1 + (next_random(seed) % 20) as u64;
    unit.snapshot.reference.owner_service = "compat-test".into();
    unit.snapshot.reference.owner_assignment_version = 1;
    let sources = ["", "随机源 \"quoted\" \\ 😀", "Δέλτα/路径\n"];
    unit.snapshot.source = sources[(*seed as usize) % sources.len()].into();
    *seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
    let gaps = (*seed as usize) % 4;
    unit.snapshot.history_gaps = (0..gaps)
        .map(|i| Gap {
            from: (i * 3) as u64,
            to: (i * 3 + 1) as u64,
            reason: format!("缺口-{i} \\\"x\\\""),
        })
        .collect();
    if kind == "BLOCK_COMMIT" || kind == "REORG_COMMIT" {
        let pair = unit.snapshot.pools.iter().find(|p| p.v2.is_some());
        let cl = unit.snapshot.pools.iter().find(|p| p.v3.is_some());
        if let (Some(pair), Some(cl)) = (pair, cl) {
            let b = &unit.snapshot.reference.block;
            let tx = format!("0x{}", random_hex(seed, 32));
            let spacing = cl.v3.as_ref().unwrap().tick_spacing;
            let (lower, upper) = match next_random(seed) % 3 {
                0 => {
                    let lower = -spacing * (2 + (next_random(seed) % 20) as i32);
                    (lower, -spacing)
                }
                1 => (
                    -spacing * (1 + (next_random(seed) % 20) as i32),
                    spacing * (1 + (next_random(seed) % 20) as i32),
                ),
                _ => {
                    let lower = spacing;
                    (lower, spacing * (2 + (next_random(seed) % 20) as i32))
                }
            };
            let owner = random_address(seed);
            let sender = random_address(seed);
            let amount0 = random_amount(seed, 256);
            let amount1 = random_amount(seed, 256);
            let liquidity = if next_random(seed) % 16 == 0 {
                "340282366920938463463374607431768211455".to_owned()
            } else if next_random(seed) % 12 == 0 {
                "0".to_owned()
            } else if next_random(seed) % 12 == 0 {
                "1".to_owned()
            } else {
                random_amount(seed, 100)
            };
            let mut all_liq = vec![
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 1),"tx_hash":tx,"tx_index":0,"log_index":1,"pool_id":pair.pool_id,"token0":pair.token0,"token1":pair.token1,"kind":"MINT","sender":sender,"recipient":"","amount0":amount0,"amount1":amount1,"amount_unit":"token-atom"}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 2),"tx_hash":tx,"tx_index":0,"log_index":2,"pool_id":pair.pool_id,"token0":pair.token0,"token1":pair.token1,"kind":"BURN","sender":sender,"recipient":random_address(seed),"amount0":random_amount(seed,256),"amount1":random_amount(seed,256),"amount_unit":"token-atom"}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 3),"tx_hash":tx,"tx_index":0,"log_index":3,"pool_id":cl.pool_id,"token0":cl.token0,"token1":cl.token1,"kind":"MINT","sender":random_address(seed),"recipient":"","amount0":random_amount(seed,256),"amount1":random_amount(seed,256),"amount_unit":"token-atom","concentrated":{"owner":owner,"tick_lower":lower,"tick_upper":upper,"liquidity":liquidity}}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 4),"tx_hash":tx,"tx_index":0,"log_index":4,"pool_id":cl.pool_id,"token0":cl.token0,"token1":cl.token1,"kind":"BURN","sender":"","recipient":"","amount0":random_amount(seed,256),"amount1":random_amount(seed,256),"amount_unit":"token-atom","concentrated":{"owner":random_address(seed),"tick_lower":lower,"tick_upper":upper,"liquidity":random_amount(seed,100)}}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 5),"tx_hash":tx,"tx_index":0,"log_index":5,"pool_id":pair.pool_id,"token0":pair.token0,"token1":pair.token1,"kind":"MINT","sender":random_address(seed),"recipient":"","amount0":random_amount(seed,256),"amount1":random_amount(seed,256),"amount_unit":"token-atom"}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, 6),"tx_hash":tx,"tx_index":0,"log_index":6,"pool_id":pair.pool_id,"token0":pair.token0,"token1":pair.token1,"kind":"SYNC","sender":"","recipient":"","amount0":pair.reserve0,"amount1":pair.reserve1,"amount_unit":"token-atom"}),
            ];
            let event_count = match seq % 5 {
                0 | 1 => 6,
                2 => 0,
                _ => next_random(seed) % 7,
            };
            let sync = all_liq.pop().unwrap();
            for i in (1..all_liq.len()).rev() {
                let j = next_random(seed) as usize % (i + 1);
                all_liq.swap(i, j);
            }
            all_liq.push(sync);
            for (i, event) in all_liq.iter_mut().enumerate() {
                let log = (i + 1) as u64;
                event["log_index"] = json!(log);
                event["event_id"] = json!(format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, log));
            }
            let liq = all_liq[..event_count.min(all_liq.len())].to_vec();
            let log_index = 10;
            let swap_pool_is_cl = next_random(seed) % 2 == 0;
            let swap_pool = if swap_pool_is_cl { cl } else { pair };
            let swaps = vec![
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, log_index),"tx_hash":tx,"tx_index":0,"log_index":log_index,"pool_id":swap_pool.pool_id,"token0":swap_pool.token0,"token1":swap_pool.token1,"amount0_in":random_amount(seed,256),"amount1_in":"0","amount0_out":"0","amount1_out":random_amount(seed,256)}),
                json!({"event_id":format!("{}/{}/{}/{}", b.chain_key, b.hash, 0, log_index + 1),"tx_hash":tx,"tx_index":0,"log_index":log_index + 1,"pool_id":swap_pool.pool_id,"token0":swap_pool.token0,"token1":swap_pool.token1,"amount0_in":"0","amount1_in":random_amount(seed,256),"amount0_out":random_amount(seed,256),"amount1_out":"0"}),
            ];
            let mut reverted = Vec::new();
            if kind == "REORG_COMMIT" {
                let n = 1 + next_random(seed) % 3;
                let mut chain = Vec::new();
                let mut parent = b.parent_hash.clone();
                for i in 0..n {
                    let hash = format!("0x{}", random_hex(seed, 32));
                    chain.push(json!({"chain_key":b.chain_key,"number_or_slot":b.number_or_slot + i as u64,"hash":hash,"parent_hash":parent,"timestamp_ms":b.timestamp_ms + i as u64 * 1000}));
                    parent = chain.last().unwrap()["hash"].as_str().unwrap().into();
                }
                chain.reverse();
                reverted = chain;
            }
            let value = json!({"schema_version":1,"decoder_version":"uniswap-v2-v3-swaps/1+pair-liquidity/1+cl-liquidity/1","blocks":[{"block":b,"swaps":swaps,"liquidity":liq}],"reverted_blocks":reverted});
            unit.normalized_facts = Some(serde_json::from_value(value).unwrap());
        }
    }
    unit
}

#[test]
fn deterministic_random_records_and_chunk_boundaries() {
    let kinds = [
        "ONLINE_BASELINE_COMMIT",
        "BLOCK_COMMIT",
        "REORG_BEGIN",
        "REORG_COMMIT",
        "ONLINE_SCOPE_REVOKED",
    ];
    let mut seed = 0x584f4e45u64;
    let mut seen = [0usize; 5];
    for i in 0..30u64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let kind = kinds[(seed as usize) % kinds.len()];
        seen[(seed as usize) % kinds.len()] += 1;
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let source_bytes = if i == 0 {
            0
        } else {
            4096 + (seed as usize % 1024)
        };
        let mut unit = random_unit(i + 1, kind, &mut seed);
        if i == 0 {
            unit.snapshot.source.clear();
        } else {
            unit.snapshot.source.push_str(&"j".repeat(source_bytes));
        }
        let raw = encode_unit(&unit).unwrap();
        for chunk_bytes in [raw.len() - 1, raw.len(), raw.len() + 1] {
            let chunk_bytes = chunk_bytes.max(1024);
            let frames = encode(&unit, chunk_bytes).unwrap_or_else(|e| {
                panic!(
                    "encode failed i={i} kind={kind} pools={:?} ref_chain={} scope={} error={e:?}",
                    unit.snapshot
                        .pools
                        .iter()
                        .map(|p| (&p.pool_id, &p.chain_key))
                        .collect::<Vec<_>>(),
                    unit.snapshot.reference.block.chain_key,
                    unit.snapshot.reference.scope_hash
                )
            });
            let got = complete(&frames);
            assert_eq!(got.kind, kind);
            assert_eq!(got.snapshot.reference, unit.snapshot.reference);
            if i == 0 {
                assert!(got.snapshot.source.is_empty());
            }
            assert_eq!(encode_unit(&got).unwrap(), raw);
            for frame in frames {
                let wire = encode_frame(&frame).unwrap();
                let decoded = decode_frame(&wire).unwrap();
                assert_eq!(decoded.schema_version, frame.schema_version);
                assert_eq!(decoded.unit_id, frame.unit_id);
                assert_eq!(decoded.kind, frame.kind);
                assert_eq!(decoded.reference, frame.reference);
                assert_eq!(decoded.payload_sha256, frame.payload_sha256);
                assert_eq!(decoded.payload_bytes, frame.payload_bytes);
                assert_eq!(decoded.chunk_count, frame.chunk_count);
                assert_eq!(decoded.chunk_index, frame.chunk_index);
                assert_eq!(decoded.data_hex, frame.data_hex);
            }
        }
    }
    assert!(
        seen.iter().all(|count| *count > 0),
        "seed missed a kind: {seen:?}"
    );
}

#[test]
fn generated_unit_coverage_and_round_trip() {
    let kinds = [
        "ONLINE_BASELINE_COMMIT",
        "BLOCK_COMMIT",
        "REORG_BEGIN",
        "REORG_COMMIT",
        "ONLINE_SCOPE_REVOKED",
    ];
    let mut seed = 0x6a6f7572_u64;
    let mut seen = [0usize; 13];
    let mut spacing_seen = [0usize; 4];
    let mut tick_count_seen = [0usize; 9];
    let mut distinct_ticks = HashSet::new();
    let mut distinct_nets = HashSet::new();
    let mut current_position = [0usize; 4];
    let mut interval_position = [0usize; 3];
    let mut event_kinds = [0usize; 3];
    let mut amount_values: HashMap<String, HashSet<String>> = HashMap::new();
    for i in 0..200u64 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let kind = kinds[(seed as usize) % kinds.len()];
        let unit = random_unit(20000 + i, kind, &mut seed);
        let raw = encode_unit(&unit).unwrap();
        let decoded = decode_unit(&raw).unwrap();
        assert_eq!(
            serde_json::to_value(&decoded).unwrap(),
            serde_json::to_value(&unit).unwrap()
        );
        assert_eq!(encode_unit(&decoded).unwrap(), raw);
        for pool in &unit.snapshot.pools {
            if let Some(v3) = &pool.v3 {
                let spacing_index = match v3.tick_spacing {
                    1 => 0,
                    10 => 1,
                    60 => 2,
                    200 => 3,
                    other => panic!("unexpected spacing {other}"),
                };
                spacing_seen[spacing_index] += 1;
                assert!((2..=8).contains(&v3.ticks.len()));
                tick_count_seen[v3.ticks.len()] += 1;
                let min_tick = v3.ticks.first().unwrap().tick;
                let max_tick = v3.ticks.last().unwrap().tick;
                let boundary = v3.ticks.iter().any(|tick| tick.tick == v3.tick);
                for tick in &v3.ticks {
                    distinct_ticks.insert(tick.tick);
                    distinct_nets.insert(tick.liquidity_net.to_string());
                }
                if boundary {
                    current_position[3] += 1;
                } else if v3.tick < min_tick {
                    current_position[0] += 1;
                } else if v3.tick > max_tick {
                    current_position[1] += 1;
                } else {
                    current_position[2] += 1;
                }
            }
        }
        if unit.snapshot.pools.iter().any(|p| p.v2.is_some()) {
            seen[0] += 1;
        }
        if unit.snapshot.pools.iter().any(|p| p.v3.is_some()) {
            seen[1] += 1;
        }
        if unit
            .snapshot
            .pools
            .iter()
            .any(|p| p.v3.as_ref().is_some_and(|v| v.tick < 0))
        {
            seen[2] += 1;
        }
        if unit.snapshot.pools.iter().any(|p| {
            p.v3.as_ref()
                .is_some_and(|v| v.ticks.iter().any(|t| t.liquidity_net.starts_with('-')))
        }) {
            seen[3] += 1;
        }
        if let Some(facts) = &unit.normalized_facts {
            for block in &facts.blocks {
                for swap in &block.swaps {
                    for (name, amount) in [
                        ("amount0_in", swap.amount0_in.to_string()),
                        ("amount1_in", swap.amount1_in.to_string()),
                        ("amount0_out", swap.amount0_out.to_string()),
                        ("amount1_out", swap.amount1_out.to_string()),
                    ] {
                        amount_values
                            .entry(format!("SWAP.{name}"))
                            .or_default()
                            .insert(amount);
                    }
                }
                for fact in &block.liquidity {
                    let kind_index = match fact.kind.as_str() {
                        "MINT" => 0,
                        "BURN" => 1,
                        "SYNC" => 2,
                        other => panic!("unexpected liquidity kind {other}"),
                    };
                    event_kinds[kind_index] += 1;
                    for (name, amount) in [
                        ("amount0", fact.amount0.to_string()),
                        ("amount1", fact.amount1.to_string()),
                    ] {
                        amount_values
                            .entry(format!("{}.{}", fact.kind, name))
                            .or_default()
                            .insert(amount);
                    }
                    if let Some(change) = &fact.concentrated {
                        amount_values
                            .entry(format!("{}.liquidity", fact.kind))
                            .or_default()
                            .insert(change.liquidity.to_string());
                        if change.tick_upper < 0 {
                            interval_position[0] += 1;
                        } else if change.tick_lower < 0 && change.tick_upper >= 0 {
                            interval_position[1] += 1;
                        } else if change.tick_lower >= 0 {
                            interval_position[2] += 1;
                        }
                    }
                }
            }
            if facts.blocks.iter().any(|b| !b.swaps.is_empty()) {
                seen[4] += 1;
            }
            if facts.blocks.iter().any(|b| {
                b.swaps.iter().any(|s| {
                    [
                        s.amount0_in.to_string(),
                        s.amount1_in.to_string(),
                        s.amount0_out.to_string(),
                        s.amount1_out.to_string(),
                    ]
                    .iter()
                    .any(|v| v == "0")
                })
            }) {
                seen[5] += 1;
            }
            if !facts.reverted_blocks.is_empty() {
                seen[6] += 1;
            }
        }
        if !unit.snapshot.history_gaps.is_empty() {
            seen[7] += 1;
        }
        if unit.snapshot.source.is_empty() {
            seen[8] += 1;
        }
        if !unit.snapshot.source.is_empty() {
            seen[9] += 1;
        }
        if unit.normalized_facts.as_ref().is_some_and(|f| {
            f.blocks.iter().any(|b| {
                b.swaps.iter().any(|s| {
                    [
                        s.amount0_in.to_string(),
                        s.amount1_in.to_string(),
                        s.amount0_out.to_string(),
                        s.amount1_out.to_string(),
                    ]
                    .iter()
                    .any(|amount| amount.starts_with("115792089"))
                })
            })
        }) {
            seen[10] += 1;
        }
        if unit.snapshot.pools.iter().any(|p| {
            p.v3.as_ref().is_some_and(|v| {
                v.ticks
                    .iter()
                    .any(|t| !t.liquidity_net.starts_with('-') && t.liquidity_net != "0")
            })
        }) {
            seen[11] += 1;
        }
        if unit.normalized_facts.is_some() {
            seen[12] += 1;
        }
    }
    assert!(seen.iter().all(|v| *v >= 5), "generator coverage: {seen:?}");
    println!(
        "coverage spacing={spacing_seen:?} tick_counts={tick_count_seen:?} distinct_ticks={} distinct_nets={} current={current_position:?} intervals={interval_position:?} kinds={event_kinds:?} amounts={:?}",
        distinct_ticks.len(),
        distinct_nets.len(),
        amount_values
            .iter()
            .map(|(k, v)| (k, v.len()))
            .collect::<HashMap<_, _>>()
    );
    assert!(
        spacing_seen.iter().all(|v| *v >= 10),
        "spacing coverage: {spacing_seen:?}"
    );
    assert!(
        tick_count_seen[2..=8].iter().all(|v| *v >= 3),
        "tick count coverage: {tick_count_seen:?}"
    );
    assert!(
        distinct_ticks.len() >= 100,
        "distinct ticks: {}",
        distinct_ticks.len()
    );
    assert!(
        distinct_nets.len() >= 100,
        "distinct nets: {}",
        distinct_nets.len()
    );
    assert!(
        current_position.iter().all(|v| *v >= 5),
        "current tick positions: {current_position:?}"
    );
    assert!(
        interval_position.iter().all(|v| *v >= 5),
        "V3 interval positions: {interval_position:?}"
    );
    assert!(
        event_kinds.iter().all(|v| *v >= 20),
        "event kinds: {event_kinds:?}"
    );
    for (field, values) in &amount_values {
        assert!(
            values.len() >= 20,
            "amount field {field} has {} values: {:?}",
            values.len(),
            values
        );
    }
    assert!(
        amount_values.values().all(|values| values.len() >= 20),
        "amount coverage: {:?}",
        amount_values
            .iter()
            .map(|(k, v)| (k, v.len()))
            .collect::<HashMap<_, _>>()
    );
}

#[derive(Clone, Copy, Debug)]
enum Mutation {
    Missing,
    Duplicate,
    OutOfOrder,
    WrongSequence,
    Truncate,
    Empty,
    Flip,
    Digest,
    Count,
    Unknown,
    OldGeneration,
    Oversized,
    SwapRecord,
}

#[test]
fn deterministic_corruption_is_rejected_without_commit() {
    let kinds = [
        "ONLINE_BASELINE_COMMIT",
        "BLOCK_COMMIT",
        "REORG_BEGIN",
        "REORG_COMMIT",
        "ONLINE_SCOPE_REVOKED",
    ];
    let mutations = [
        Mutation::Missing,
        Mutation::Duplicate,
        Mutation::OutOfOrder,
        Mutation::WrongSequence,
        Mutation::Truncate,
        Mutation::Empty,
        Mutation::Flip,
        Mutation::Digest,
        Mutation::Count,
        Mutation::Unknown,
        Mutation::OldGeneration,
        Mutation::Oversized,
        Mutation::SwapRecord,
    ];
    for mutation in mutations {
        let mut seed = 0x51a7_u64;
        for n in 0..30u64 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let chunk_bytes = 1024 + (seed as usize % 512);
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let kind = kinds[(seed as usize) % kinds.len()];
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let first_unit = random_unit(100 + n, kind, &mut seed);
            let mut first_unit = first_unit;
            first_unit
                .snapshot
                .source
                .push_str(&"j".repeat(4096 + next_random(&mut seed) % 8192));
            let first = encode(&first_unit, chunk_bytes).unwrap();
            let mut second_unit = first_unit.clone();
            second_unit.snapshot.reference.journal_seq = 1000 + n;
            let second = encode(&second_unit, chunk_bytes).unwrap();
            let mut broken = first.clone();
            let target = 1 + next_random(&mut seed) % (broken.len() - 3);
            match mutation {
                Mutation::Missing => {
                    broken.remove(target);
                }
                Mutation::Duplicate => broken[target + 1] = broken[target].clone(),
                Mutation::OutOfOrder => {
                    let i = 1 + next_random(&mut seed) % (broken.len() - 3);
                    broken.swap(i, i + 1);
                }
                Mutation::WrongSequence => {
                    let wrong = 2 + next_random(&mut seed) % (broken.len() - 3);
                    broken[wrong].chunk_index = broken[wrong - 1].chunk_index;
                }
                Mutation::Truncate => {
                    let mut raw = hex::decode(&broken[target].data_hex).unwrap();
                    let remove = 1 + next_random(&mut seed) % (raw.len() - 2);
                    raw.truncate(raw.len() - remove);
                    broken[target].data_hex = hex::encode(raw);
                }
                Mutation::Empty => broken[target].data_hex.clear(),
                Mutation::Flip => {
                    let mut raw = hex::decode(&broken[target].data_hex).unwrap();
                    let pos = next_random(&mut seed) % raw.len();
                    raw[pos] ^= 1 << (next_random(&mut seed) % 8);
                    broken[target].data_hex = hex::encode(raw);
                }
                Mutation::Digest => {
                    for frame in &mut broken {
                        frame.payload_sha256 = "0".repeat(64);
                    }
                }
                Mutation::Count => {
                    for frame in &mut broken {
                        frame.chunk_count += 1;
                    }
                }
                Mutation::Unknown => broken[target].kind = "NOT_A_FRAME".into(),
                Mutation::OldGeneration => broken[target].reference.online_generation = 0,
                Mutation::Oversized => broken[0].payload_bytes = (8 << 20) + 1,
                Mutation::SwapRecord => {
                    let i = 1 + next_random(&mut seed) % (broken.len() - 3);
                    broken[i] = second[i].clone();
                }
            }
            let mut assembler = Assembler::new(8 << 20);
            let mut committed = false;
            let mut rejected = None;
            for frame in broken {
                match assembler.push(frame) {
                    Ok(Some(_)) => committed = true,
                    Ok(None) => {}
                    Err(error) => {
                        let code = error.0.as_str();
                        let allowed = match mutation {
                            Mutation::Missing
                            | Mutation::Duplicate
                            | Mutation::OutOfOrder
                            | Mutation::WrongSequence => code == "JOURNAL_CHUNK_SEQUENCE",
                            Mutation::Truncate | Mutation::Count => {
                                code == "JOURNAL_INCOMPLETE_COMMIT"
                            }
                            Mutation::Empty => code == "JOURNAL_CHUNK_SIZE",
                            Mutation::Flip | Mutation::Digest => code == "JOURNAL_PAYLOAD_CHECKSUM",
                            Mutation::Unknown => code == "JOURNAL_FRAME_KIND",
                            Mutation::OldGeneration | Mutation::SwapRecord => {
                                code == "JOURNAL_FRAME_IDENTITY"
                            }
                            Mutation::Oversized => code == "JOURNAL_FRAME_INVALID",
                        };
                        assert!(allowed, "mutation {mutation:?} returned {code} at n={n}, target={target}, len={}", first.len());
                        rejected = Some(code.to_owned());
                        break;
                    }
                }
            }
            assert!(
                !committed,
                "mutation {mutation:?} committed on iteration {n}"
            );
            assert!(rejected.is_some(), "mutation {mutation:?} had no error");
            let mut got = None;
            for frame in second.iter().cloned() {
                got = Some(assembler.push(frame).unwrap());
            }
            let got = got.flatten().expect("same assembler did not recover");
            assert_eq!(got.snapshot.reference.journal_seq, 1000 + n);
            let committed_seq = got.snapshot.reference.journal_seq;
            assert_eq!(
                assembler.push(second[1].clone()).unwrap_err().0,
                "JOURNAL_BEGIN_REQUIRED"
            );
            assert_eq!(got.snapshot.reference.journal_seq, committed_seq);
        }
    }
}

#[test]
fn generated_go_contract_is_readable() {
    let vectors: Vec<CompatVector> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../chain-parser-go/internal/journal/tests/journal-go-generated.json"
    )))
    .unwrap();
    assert!(vectors.len() >= 20);
    assert_fixture_coverage(&vectors, "Go-generated");
    for vector in vectors {
        let unit = decode_wire_vector(&vector);
        assert_eq!(unit.kind, vector.kind);
    }
}

#[test]
fn wire_corruption_is_rejected() {
    let vectors: Vec<CompatVector> = serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../chain-parser-go/internal/journal/tests/journal-go-generated.json"
    )))
    .unwrap();
    let mut seed = 0x77c0de_u64;
    for mode in 0..3 {
        let mut rejected_count = 0;
        let mut harmless_count = 0;
        for _ in 0..30 {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let vector = &vectors[(seed as usize) % vectors.len()];
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let index = (seed as usize) % vector.wire_base64.len();
            let mut wires: Vec<Vec<u8>> = vector
                .wire_base64
                .iter()
                .map(|s| base64_decode(s))
                .collect();
            match mode {
                0 => {
                    let remove = 1 + next_random(&mut seed) % (wires[index].len() - 1);
                    let new_len = wires[index].len() - remove;
                    wires[index].truncate(new_len);
                }
                1 => {
                    let pos = next_random(&mut seed) % wires[index].len();
                    wires[index][pos] ^= 1 << (next_random(&mut seed) % 8);
                }
                _ => {
                    let tail = 1 + next_random(&mut seed) % 8;
                    for _ in 0..tail {
                        wires[index].push(next_random(&mut seed) as u8);
                    }
                }
            }
            let mut decoded = Vec::with_capacity(wires.len());
            let mut rejected = false;
            let mut rejection_code = None;
            for raw in wires {
                match decode_frame(&raw) {
                    Ok(frame) => decoded.push(frame),
                    Err(error) => {
                        rejection_code = Some(error.0);
                        rejected = true;
                        break;
                    }
                }
            }
            if !rejected {
                let mut assembler = Assembler::new(8 << 20);
                for frame in decoded.iter().cloned() {
                    if let Err(error) = assembler.push(frame) {
                        rejection_code = Some(error.0);
                        rejected = true;
                        break;
                    }
                }
            }
            if !rejected {
                let mut assembler = Assembler::new(8 << 20);
                let mut accepted = None;
                for frame in decoded.iter().cloned() {
                    accepted = Some(assembler.push(frame).unwrap());
                }
                let got = accepted.flatten().expect("wire accepted without commit");
                assert_eq!(
                    encode_unit(&got).unwrap(),
                    encode_unit(&vector.expected).unwrap()
                );
                harmless_count += 1;
                continue;
            }
            rejected_count += 1;
            let code = rejection_code.expect("wire rejection had no category");
            {
                assert!(
                    matches!(
                        code.as_str(),
                        "JOURNAL_PROTOBUF_FRAME"
                            | "JOURNAL_FRAME_INVALID"
                            | "JOURNAL_FRAME_IDENTITY"
                            | "JOURNAL_CHUNK_SEQUENCE"
                            | "JOURNAL_CHUNK_SIZE"
                            | "JOURNAL_PAYLOAD_CHECKSUM"
                            | "JOURNAL_PAYLOAD_IDENTITY"
                            | "JOURNAL_FRAME_KIND"
                            | "WIRE_REFERENCE_REQUIRED"
                            | "INVALID_CHAIN_KEY"
                            | "WIRE_DIGEST_WIDTH"
                            | "JOURNAL_INCOMPLETE_COMMIT"
                    ),
                    "wire rejection category {code} is not in the cross-language contract"
                );
            }
        }
        assert_eq!(rejected_count + harmless_count, 30);
    }
}

#[test]
fn oversized_declaration_rejects_before_reservation() {
    let frames = encode(&case(7701, "BLOCK_COMMIT", 0), 1024).unwrap();
    for declared in [0, (8 << 20) - 1, 8 << 20, (8 << 20) + 1] {
        let mut begin = frames[0].clone();
        begin.payload_bytes = declared;
        let mut assembler = Assembler::new(8 << 20);
        let result = assembler.push(begin);
        match declared {
            0 => {
                assert_eq!(result.unwrap_err().0, "JOURNAL_FRAME_INVALID");
                assert!(!assembler.in_progress());
            }
            1..=8_388_608 => {
                assert!(result.is_ok());
                assert!(assembler.in_progress());
            }
            _ => {
                assert_eq!(result.unwrap_err().0, "JOURNAL_FRAME_INVALID");
                assert!(!assembler.in_progress());
            }
        }
    }
}

#[test]
fn v3_burn_tick_lower_survives_encoding() {
    let mut seed = 0x76636231_u64;
    let unit = random_unit(20000, "BLOCK_COMMIT", &mut seed);
    let want = unit
        .normalized_facts
        .as_ref()
        .and_then(|facts| {
            facts
                .blocks
                .iter()
                .flat_map(|b| b.liquidity.iter())
                .find_map(|f| {
                    (f.kind == "BURN")
                        .then(|| f.concentrated.as_ref().map(|c| c.tick_lower))
                        .flatten()
                })
        })
        .expect("random generator did not produce a V3 BURN");
    let raw = encode_unit(&unit).unwrap();
    let decoded = decode_unit(&raw).unwrap();
    assert!(decoded
        .normalized_facts
        .unwrap()
        .blocks
        .iter()
        .flat_map(|b| b.liquidity.iter())
        .any(|f| {
            f.kind == "BURN"
                && f.concentrated
                    .as_ref()
                    .is_some_and(|c| c.tick_lower == want)
        }));
}

#[test]
fn rust_fixture_is_generated_for_go_when_requested() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../chain-parser-go/internal/journal/tests/journal-rust-generated.json");
    if std::env::var("XONE_GENERATE_JOURNAL_FIXTURES").as_deref() == Ok("1") {
        let kinds = [
            "ONLINE_BASELINE_COMMIT",
            "BLOCK_COMMIT",
            "REORG_BEGIN",
            "REORG_COMMIT",
            "ONLINE_SCOPE_REVOKED",
        ];
        let mut seed = 0x6a6f7572_u64;
        let vectors: Vec<CompatVector> = (0..20)
            .map(|i| {
                let kind = kinds[i % kinds.len()];
                let mut expected = random_unit(9100 + i as u64 * 5, kind, &mut seed);
                expected.snapshot.pools.truncate(2);
                if let Some(facts) = &mut expected.normalized_facts {
                    if let Some(change) = facts
                        .blocks
                        .iter_mut()
                        .flat_map(|b| b.liquidity.iter_mut())
                        .find_map(|f| f.concentrated.as_mut())
                    {
                        change.liquidity = Amount::from_str(
                            "340282366920938463463374607431768211455",
                        )
                        .unwrap();
                    }
                    for block in &mut facts.blocks {
                        block.swaps.truncate(1);
                    }
                    if let Some(swap) = facts.blocks.iter_mut().flat_map(|b| b.swaps.iter_mut()).next() {
                        swap.amount0_in = Amount::from_str(
                            "115792089237316195423570985008687907853269984665640564039457584007913129639935",
                        ).unwrap();
                    }
                }
                let mut versions = expected
                    .snapshot
                    .pools
                    .iter()
                    .map(|p| p.adapter_version.clone())
                    .collect::<Vec<_>>();
                versions.sort();
                expected.snapshot.reference.adapter_set_hash = hash(&versions).unwrap();
                expected.snapshot.reference.scope_hash =
                    scope_hash(&expected.snapshot.pools).unwrap();
                let frames = encode(&expected, 65536).unwrap();
                let wire_base64 = frames
                    .iter()
                    .map(|frame| base64_encode(&encode_frame(frame).unwrap()))
                    .collect();
                CompatVector {
                    kind: (*kind).into(),
                    wire_base64,
                    expected,
                }
            })
            .collect();
        std::fs::write(&path, serde_json::to_vec(&vectors).unwrap()).unwrap();
    }
    assert!(
        path.exists(),
        "missing Rust-generated fixture at {}",
        path.display()
    );
    let vectors: Vec<CompatVector> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(vectors.len(), 20);
    assert_fixture_coverage(&vectors, "Rust-generated");
    for vector in vectors {
        let unit = decode_wire_vector(&vector);
        assert_eq!(unit.kind, vector.kind);
    }
}
