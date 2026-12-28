//! Orca Whirlpool fixed TickArray independent encoder.
use super::*;
use xone_domain::orca::{OrcaTick, OrcaTickArray};
use xone_domain::Amount;
use xone_solana_ingest::orca::decode_orca_whirlpool;

const PROGRAM: &str = "whirLbMiicVdio4qvUfM5KAg6Ct8VwpYzGff3uctyCc";
const PD: &str = "CtXfPzz36dH5Ws4UYKZvrQ1Xqzn42ecDW6y8NKuiN8nD";
const MIN_TICK: i32 = -443636;
const MAX_TICK: i32 = 443636;
const WHIRLPOOL_DISC: [u8; 8] = [63, 149, 209, 12, 225, 128, 99, 9];
const CONFIG_DISC: [u8; 8] = [157, 20, 49, 224, 217, 87, 193, 254];
const TICK_DISC: [u8; 8] = [69, 97, 189, 190, 110, 7, 66, 187];

fn independent_sqrt_price(tick: i32) -> u128 {
    // Independent high precision reconstruction. The decoder checks that this
    // value lies in the selected tick interval.
    ((2f64).powi(64) * 1.0001f64.powf(f64::from(tick) / 2.0) * 1.0000000001).round() as u128
}

fn tick_array(
    start: i32,
    pool: &str,
    spacing: u16,
    entries: Vec<(usize, i128, u128, u128, u128)>,
) -> (String, Vec<u8>, OrcaTickArray) {
    let mut entries = entries;
    entries.sort_by_key(|entry| entry.0);
    let address = pda(
        &[b"tick_array", &bytes(pool), start.to_string().as_bytes()],
        PROGRAM,
    )
    .0;
    let mut d = vec![0u8; 9988];
    put(&mut d, 0, TICK_DISC);
    put(&mut d, 8, start.to_le_bytes());
    let mut ticks = Vec::new();
    let mut bitmap = 0u128;
    for (slot, item_net, gross, fee0, fee1) in entries {
        let offset = 12 + slot * 113;
        bitmap |= 1u128 << slot;
        d[offset] = 1;
        put(&mut d, offset + 1, item_net.to_le_bytes());
        put(&mut d, offset + 17, gross.to_le_bytes());
        put(&mut d, offset + 33, fee0.to_le_bytes());
        put(&mut d, offset + 49, fee1.to_le_bytes());
        assert!(d[offset + 65..offset + 113].iter().all(|b| *b == 0));
        ticks.push(OrcaTick {
            reward_growths_outside: Vec::new(),
            tick: start + slot as i32 * i32::from(spacing),
            liquidity_gross: Amount(gross.into()),
            liquidity_net: item_net.to_string(),
            fee_growth_outside0: Amount(fee0.into()),
            fee_growth_outside1: Amount(fee1.into()),
        });
    }
    put_key(&mut d, 9956, pool);
    (
        address.clone(),
        d,
        OrcaTickArray {
            address,
            start_tick_index: start,
            layout: "fixed".into(),
            initialized_bitmap: Amount(bitmap.into()),
            ticks,
        },
    )
}

#[test]
fn random_orca_whirlpool_independent_layout() {
    let mut rng = Rng(0x8f31_19b0_6c2d_a45e);
    let mut valid = 0;
    let mut counts = BTreeMap::new();
    for i in 0..SAMPLES {
        let mut bank = Bank::new(PROGRAM, PD, &mut rng, i);
        let mint0 = key(1 + (rng.next() % 40) as u8);
        let mint1 = key(100 + (rng.next() % 100) as u8);
        let cfg_key = key(200 + (rng.next() % 40) as u8);
        let tick_current = match i % 8 {
            0 => -443500,
            1 => -1,
            2 => 0,
            3 => 1,
            4 => 443500,
            _ => (rng.next() % 887_273) as i32 + MIN_TICK,
        };
        let spacing = if matches!(i % 8, 0 | 4) {
            [1u16, 2, 4, 8][(rng.next() % 4) as usize]
        } else {
            [1u16, 2, 4, 8, 16, 32, 64, 128][(rng.next() % 8) as usize]
        };
        let span = 88 * i32::from(spacing);
        let current_start = tick_current.div_euclid(span) * span;
        let min_start = MIN_TICK.div_euclid(span) * span;
        let starts = if current_start - 2 * span < min_start {
            [
                current_start,
                current_start + span,
                current_start + 2 * span,
            ]
        } else if current_start + 2 * span > MAX_TICK {
            [
                current_start - 2 * span,
                current_start - span,
                current_start,
            ]
        } else {
            [current_start - span, current_start, current_start + span]
        };
        let sqrt_price = match tick_current {
            -443500 => 4_324_352_399,
            -1 => 18_445_821_805_675_392_311,
            0 => 1u128 << 64,
            1 => 18_447_666_387_855_959_850,
            443500 => 78_689_786_464_075_983_699_238_871_891,
            _ => independent_sqrt_price(tick_current),
        };
        let (pool, bump) = pda(
            &[
                b"whirlpool",
                &bytes(&cfg_key),
                &bytes(&mint0),
                &bytes(&mint1),
                &spacing.to_le_bytes(),
            ],
            PROGRAM,
        );
        let oracle = pda(&[b"oracle", &bytes(&pool)], PROGRAM).0;
        let vaults = [
            key(41 + (rng.next() % 29) as u8),
            key(240 + (rng.next() % 15) as u8),
        ];
        let fee: u16 = (rng.next() % 60001) as u16;
        let p: PoolConfig = serde_json::from_value(json!({
            "id":pool,"protocol":"orca-whirlpools-static","program_id":PROGRAM,
            "token0":mint0,"token1":mint1,
            "accounts":[pool,vaults[0],vaults[1],cfg_key,mint0,mint1],
            "fee_numerator":fee,"fee_denominator":1000000,
            "orca_whirlpool":{"expected_programdata":PD,"expected_program_code_sha256":hash(CODE),
              "expected_deployed_slot":50,"expected_token_program_code_sha256":hash(TOKEN_CODE),
              "tick_array_starts":starts,"max_steps":8192}
        }))
        .unwrap();
        let mut config = vec![0u8; 108];
        put(&mut config, 0, CONFIG_DISC);
        put(&mut config, 104, 300u16.to_le_bytes());
        bank.accounts
            .insert(cfg_key.clone(), account(PROGRAM, config, false));
        let raw = [rng.edge(i).max(1), rng.edge(i + 3).max(1)];
        let mint0_decimals = (rng.next() % 10) as u8;
        let mint1_decimals = (rng.next() % 10) as u8;
        bank.spl(&mint0, &vaults[0], &pool, mint0_decimals, raw[0]);
        bank.spl(&mint1, &vaults[1], &pool, mint1_decimals, raw[1]);
        let liquidity = rng.edge128(i + 9);
        let protocol_fee_rate = (rng.next() % 2_500 + 1) as u16;
        let owed0 = rng.edge(i + 5);
        let owed1 = rng.edge(i + 6);
        let growth0 = rng.edge128(i + 1);
        let growth1 = rng.edge128(i + 2);
        let mut state = vec![0u8; 653];
        put(&mut state, 0, WHIRLPOOL_DISC);
        state[40] = bump;
        put(&mut state, 41, spacing.to_le_bytes());
        put(&mut state, 43, spacing.to_le_bytes());
        put(&mut state, 45, fee.to_le_bytes());
        put(&mut state, 47, protocol_fee_rate.to_le_bytes());
        put(&mut state, 49, liquidity.to_le_bytes());
        put(&mut state, 65, sqrt_price.to_le_bytes());
        put(&mut state, 81, tick_current.to_le_bytes());
        put_key(&mut state, 8, &cfg_key);
        put_key(&mut state, 101, &mint0);
        put_key(&mut state, 133, &vaults[0]);
        put_key(&mut state, 181, &mint1);
        put_key(&mut state, 213, &vaults[1]);
        put(&mut state, 85, owed0.to_le_bytes());
        put(&mut state, 93, owed1.to_le_bytes());
        put(&mut state, 165, growth0.to_le_bytes());
        put(&mut state, 245, growth1.to_le_bytes());
        put(&mut state, 261, (bank.now - rng.next() % 100).to_le_bytes());
        bank.accounts
            .insert(pool.clone(), account(PROGRAM, state, false));
        let mut expected_arrays = Vec::new();
        let mut array_ids = Vec::new();
        for (n, start) in starts.into_iter().enumerate() {
            let mut entries: Vec<(usize, i128, u128, u128, u128)> = Vec::new();
            for (j, slot) in [0usize, 87, (rng.next() % 88) as usize]
                .into_iter()
                .enumerate()
            {
                if entries.iter().any(|(old, ..)| *old == slot) {
                    continue;
                }
                let net = match (i + n + j) % 8 {
                    0 => i128::MAX,
                    1 => i128::MIN,
                    2 => -1,
                    3 => 1,
                    _ => {
                        let raw = rng.wide();
                        if raw & (1u128 << 127) != 0 {
                            (raw & !(1u128 << 127)) as i128
                        } else {
                            -(raw as i128)
                        }
                    }
                };
                let gross = rng.edge128(i + n + j + 3).max(net.unsigned_abs()).max(1);
                entries.push((
                    slot,
                    net,
                    gross,
                    rng.edge128(i + n + j + 5),
                    rng.edge128(i + n + j + 6),
                ));
            }
            let (id, d, exp) = tick_array(start, &pool, spacing, entries);
            bank.accounts.insert(id.clone(), account(PROGRAM, d, false));
            array_ids.push(id);
            expected_arrays.push(exp);
        }
        bank.accounts
            .insert(oracle.clone(), account(SYSTEM, Vec::new(), false));
        let chain = finalized(&p);
        let decode = |a: &Accounts| decode_orca_whirlpool(&chain, &p, a, bank.slot);
        let pool_decoded =
            decode(&bank.accounts).unwrap_or_else(|e| panic!("Orca sample {i}: {e:?}"));
        check_pair(&pool_decoded, &p, u64::from(fee));
        let s = pool_decoded.orca_whirlpool.as_ref().unwrap();
        assert_eq!(s.program_id, PROGRAM);
        assert_eq!(s.programdata, PD);
        assert_eq!(s.vault0, vaults[0]);
        assert_eq!(s.vault1, vaults[1]);
        assert_eq!(s.whirlpools_config, cfg_key);
        assert_eq!(s.bank_slot, bank.slot);
        assert_eq!(s.bank_epoch, bank.epoch);
        assert_eq!(s.bank_unix_timestamp, bank.now);
        assert_eq!(s.fee_rate, u32::from(fee));
        assert_eq!(s.protocol_fee_rate, u32::from(protocol_fee_rate));
        assert_eq!(s.protocol_fee_owed0, owed0);
        assert_eq!(s.protocol_fee_owed1, owed1);
        assert_eq!(s.fee_growth_global0, Amount(growth0.into()));
        assert_eq!(s.fee_growth_global1, Amount(growth1.into()));
        assert_eq!(s.mint0_decimals, u32::from(mint0_decimals));
        assert_eq!(s.mint1_decimals, u32::from(mint1_decimals));
        assert_eq!(s.raw_vault0, raw[0]);
        assert_eq!(s.raw_vault1, raw[1]);
        assert_eq!(s.tick_current_index, tick_current);
        assert!((MIN_TICK - 1..=MAX_TICK).contains(&tick_current));
        assert_eq!(s.tick_spacing, u32::from(spacing));
        assert_eq!(s.sqrt_price_x64, Amount(sqrt_price.into()));
        assert_eq!(s.liquidity.0, liquidity.into());
        assert_eq!(s.tick_arrays, expected_arrays);
        valid += 1;
        if i < TRIALS {
            let mut bad = Corruptions {
                accounts: &bank.accounts,
                decode: &decode,
                counts: &mut counts,
            };
            bad.reject("truncate", &pool, "ACCOUNT_OWNER_OR_LAYOUT", |a| {
                a.data.truncate(1 + (rng.next() as usize % 652))
            });
            bad.reject("extend", &pool, "ACCOUNT_OWNER_OR_LAYOUT", |a| {
                a.data.push(rng.next() as u8)
            });
            bad.reject("discriminator", &pool, "ORCA_CONFIG_LAYOUT_OR_FLAGS", |a| {
                rng.flip(&mut a.data[..8])
            });
            bad.reject("owner", &pool, "ACCOUNT_OWNER_OR_LAYOUT", |a| {
                a.owner = key((rng.next() % 255) as u8)
            });
            bad.reject("mint", &vaults[0], "POOL_ACCOUNT_IDENTITY", |a| {
                rng.flip(&mut a.data[..32])
            });
            bad.reject("authority", &vaults[0], "POOL_ACCOUNT_IDENTITY", |a| {
                rng.flip(&mut a.data[32..64])
            });
            bad.reject("foreign array", &array_ids[0], "ORCA_ARRAY_IDENTITY", |a| {
                put_key(&mut a.data, 9956, &key(251))
            });
            bad.reject("array start", &array_ids[0], "ORCA_ARRAY_IDENTITY", |a| {
                put(&mut a.data, 8, 1i32.to_le_bytes())
            });
            bad.reject("slot", CLOCK, "CLOCK_CONTEXT_MISMATCH", |a| {
                put(&mut a.data, 0, bank.slot.wrapping_add(1).to_le_bytes())
            });
            bad.reject("swap", &pool, "POOL_ACCOUNT_IDENTITY", |a| {
                let m0 = a.data[101..133].to_vec();
                let m1 = a.data[181..213].to_vec();
                a.data[101..133].copy_from_slice(&m1);
                a.data[181..213].copy_from_slice(&m0);
            });
        }
    }
    assert_eq!(valid, SAMPLES);
    for name in [
        "truncate",
        "extend",
        "discriminator",
        "owner",
        "mint",
        "authority",
        "foreign array",
        "array start",
        "slot",
        "swap",
    ] {
        assert_eq!(counts.get(name).copied(), Some(TRIALS), "{name}");
    }
}

#[test]
fn rpc_account_decoders_cover_encoding_and_adaptive_oracle() {
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    let normal = json!({
        "owner": PROGRAM,
        "executable": false,
        "lamports": 7,
        "space": 3,
        "data": [STANDARD.encode([1u8, 2, 3]), "base64"]
    });
    let decoded = xone_solana_ingest::orca::decode_rpc_account("id", "oracle", &normal).unwrap();
    assert_eq!(decoded.data, [1, 2, 3]);
    for (bad, code) in [
        (
            json!({"executable":false,"lamports":1,"data":["AA==","base64"]}),
            "ACCOUNT_MISSING",
        ),
        (
            json!({"owner":PROGRAM,"lamports":1,"data":["AA==","base64"]}),
            "ACCOUNT_EXECUTABLE_MISSING",
        ),
        (
            json!({"owner":PROGRAM,"executable":false,"data":["AA==","base64"]}),
            "ACCOUNT_LAMPORTS_MISSING",
        ),
        (
            json!({"owner":PROGRAM,"executable":false,"lamports":1,"data":["not-base64!","base64"]}),
            "ACCOUNT_ENCODING",
        ),
    ] {
        let error = xone_solana_ingest::orca::decode_rpc_account("id", "oracle", &bad).unwrap_err();
        assert_eq!(error.0, code);
    }
    let mut oracle_data = vec![0u8; 254];
    oracle_data[..8].copy_from_slice(&Sha256::digest(b"account:Oracle")[..8]);
    let adaptive = json!({
        "owner": PROGRAM,
        "executable": false,
        "lamports": 9,
        "space": 254,
        "data": [STANDARD.encode(&oracle_data), "base64"]
    });
    assert_eq!(
        xone_solana_ingest::orca::decode_adaptive_rpc_account(&adaptive)
            .unwrap()
            .data,
        oracle_data
    );
    let mut bad_owner = adaptive.clone();
    bad_owner["owner"] = json!(SYSTEM);
    let mut bad_len = adaptive.clone();
    bad_len["data"] = json!([STANDARD.encode([0u8; 253]), "base64"]);
    let mut bad_disc = adaptive.clone();
    bad_disc["data"] = json!([STANDARD.encode([0u8; 254]), "base64"]);
    let mut bad_exec = adaptive;
    bad_exec["executable"] = json!(true);
    for (index, bad) in [bad_owner, bad_len, bad_disc, bad_exec]
        .into_iter()
        .enumerate()
    {
        let error = xone_solana_ingest::orca::decode_adaptive_rpc_account(&bad).unwrap_err();
        let expected = match index {
            0 => "SOLANA_PUBKEY_IDENTITY",
            1 => "ACCOUNT_DATA_LENGTH",
            _ => "ORCA_ADAPTIVE_ORACLE_LAYOUT",
        };
        assert_eq!(error.0, expected, "adaptive mutation {index}");
    }
}
