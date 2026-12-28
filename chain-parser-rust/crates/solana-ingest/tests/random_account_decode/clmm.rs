//! Raydium CLMM 6d7a0f82, classic SPL with TickArrayBitmapExtension.
use super::*;
use xone_domain::raydium_clmm::{RaydiumCLMMArray, RaydiumCLMMObservation, RaydiumCLMMTick};
use xone_domain::Amount;
use xone_solana_ingest::raydium_clmm::decode_raydium_clmm;

const PROGRAM: &str = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
const PROGRAM_DATA: &str = "HzD2cCXXT3UQNjMMY6kDv9w6gZ9qquSdfoGXrLL3LXx";
const PROFILE: &str = "raydium-clmm-bitmap";

// These are copied as numeric literals from the public Raydium layout. Keeping
// the arithmetic here means the expected value is independent of the decoder.
const FACTORS: [u64; 19] = [
    0xfffcb933bd6fb800,
    0xfff97272373d4000,
    0xfff2e50f5f657000,
    0xffe5caca7e10f000,
    0xffcb9843d60f7000,
    0xff973b41fa98e800,
    0xff2ea16466c9b000,
    0xfe5dee046a9a3800,
    0xfcbe86c7900bb000,
    0xf987a7253ac65800,
    0xf3392b0822bb6000,
    0xe7159475a2caf000,
    0xd097f3bdfd2f2000,
    0xa9f746462d9f8000,
    0x70d869a156f31c00,
    0x31be135f97ed3200,
    0x09aa508b5b85a500,
    0x005d6af8dedc582c,
    0x00002216e584f5fa,
];

fn price(tick: i32, rng: &mut Rng) -> u128 {
    let calculate = |value: i32| {
        let mut ratio = 1u128 << 64;
        let bits = value.unsigned_abs();
        for (i, factor) in FACTORS.into_iter().enumerate() {
            if bits & (1 << i) != 0 {
                ratio = (ratio * u128::from(factor)) >> 64;
            }
        }
        if value > 0 {
            u128::MAX / ratio
        } else {
            ratio
        }
    };
    let low = calculate(tick);
    let next = calculate(tick + 1);
    if next <= low {
        return low;
    }
    low + (next - low - 1) * (1 + rng.next() % 49) as u128 / 50
}

// Flatten PoolState's 16 words followed by the positive and negative
// extensions. Negative blocks run -1024..-513, -1536..-1025, etc.
fn bit(index: i32) -> (usize, u64) {
    if (-512..=511).contains(&index) {
        let offset = (index + 512) as usize;
        return (offset / 64, 1 << (offset % 64));
    }
    if index >= 512 {
        let offset = (index - 512) as usize;
        return (16 + offset / 64, 1 << (offset % 64));
    }
    let group = ((-index - 1) / 512 - 1) as usize;
    let offset = (group as i32 * 512 + index + (group as i32 + 2) * 512) as usize;
    (128 + offset / 64, 1 << (offset % 64))
}

fn tick_array(
    pool: &str,
    start: i32,
    spacing: i32,
    epoch: u64,
    active: bool,
    rng: &mut Rng,
) -> (RaydiumCLMMArray, RpcAccount) {
    // PDA uses big endian, account fields use little endian.
    let address = pda(
        &[b"tick_array", &bytes(pool), &start.to_be_bytes()],
        PROGRAM,
    )
    .0;
    let mut data = vec![0; 10240];
    put(&mut data, 0, [192, 155, 85, 205, 49, 249, 129, 42]);
    put_key(&mut data, 8, pool);
    put(&mut data, 40, start.to_le_bytes());
    let mut ticks = Vec::new();
    if active {
        // Only the two outermost windows can straddle the protocol limits.
        let first = ((-443635 - start + spacing - 1) / spacing).max(0);
        let last = ((443635 - start) / spacing).min(59);
        let middle = first + 1 + (rng.next() % (last - first - 1) as u64) as i32;
        for i in [first, middle, last] {
            let tick = start + i * spacing;
            let net = match rng.next() % 12 {
                0 => i128::MIN,
                1 => i128::MAX,
                2 => -1,
                3 => 0,
                _ => rng.wide() as i128,
            };
            let gross = rng
                .edge128(tick.unsigned_abs() as usize)
                .max(net.unsigned_abs())
                .max(1);
            let outside0 = rng.wide();
            let outside1 = rng.wide();
            let offset = 44 + 168 * i as usize;
            put(&mut data, offset, tick.to_le_bytes());
            put(&mut data, offset + 4, net.to_le_bytes());
            put(&mut data, offset + 20, gross.to_le_bytes());
            put(&mut data, offset + 36, outside0.to_le_bytes());
            put(&mut data, offset + 52, outside1.to_le_bytes());
            ticks.push(RaydiumCLMMTick {
                tick,
                liquidity_net: net.to_string(),
                liquidity_gross: Amount(gross.into()),
                fee_growth_outside0: Amount(outside0.into()),
                fee_growth_outside1: Amount(outside1.into()),
                limit_orders: None,
                reward_growths_outside: vec![],
            });
        }
    }
    data[10124] = ticks.len() as u8;
    put(&mut data, 10125, epoch.to_le_bytes());
    (
        RaydiumCLMMArray {
            address,
            start_tick_index: start,
            recent_epoch: epoch,
            ticks,
        },
        account(PROGRAM, data, false),
    )
}

#[test]
fn random_clmm() {
    let mut rng = Rng(0x92ae_8723_4bb2_51ce);
    let mut valid = 0;
    let mut rejected = std::collections::BTreeMap::new();
    for case in 0..SAMPLES {
        let mint0 = key(1 + (rng.next() % 125) as u8);
        let mint1 = key(128 + (rng.next() % 128) as u8);
        let index = rng.next() as u16;
        let (config, cb) = pda(&[b"amm_config", &index.to_be_bytes()], PROGRAM);
        let (pool, bump) = pda(
            &[b"pool", &bytes(&config), &bytes(&mint0), &bytes(&mint1)],
            PROGRAM,
        );
        let vault0 = pda(&[b"pool_vault", &bytes(&pool), &bytes(&mint0)], PROGRAM).0;
        let vault1 = pda(&[b"pool_vault", &bytes(&pool), &bytes(&mint1)], PROGRAM).0;
        let obs = pda(&[b"observation", &bytes(&pool)], PROGRAM).0;
        let extension = pda(
            &[b"pool_tick_array_bitmap_extension", &bytes(&pool)],
            PROGRAM,
        )
        .0;
        let slot = rng.edge(case).max(2);
        let epoch = rng.next() % 1000 + 10;
        let now = 1_700_000_000 + rng.next() % 2_000_000_000;
        let open = rng.next() % now;
        let code = b"clmm-test-code";
        let token_code = b"spl-test-code";
        let digest = format!("{:x}", Sha256::digest(code));
        let token_digest = format!("{:x}", Sha256::digest(token_code));
        let mut accounts = Accounts::new();
        let mut program = vec![0; 36];
        put(&mut program, 0, 2u32.to_le_bytes());
        put_key(&mut program, 4, PROGRAM_DATA);
        accounts.insert(PROGRAM.into(), account(LOADER, program, true));
        let mut binary = vec![0; 45];
        put(&mut binary, 0, 3u32.to_le_bytes());
        put(&mut binary, 4, 1u64.to_le_bytes());
        binary.extend_from_slice(code);
        accounts.insert(PROGRAM_DATA.into(), account(LOADER, binary, false));
        accounts.insert(TOKEN.into(), account(LOADER2, token_code.to_vec(), true));
        let mut clock = vec![0; 40];
        put(&mut clock, 0, slot.to_le_bytes());
        put(&mut clock, 16, epoch.to_le_bytes());
        put(&mut clock, 32, now.to_le_bytes());
        accounts.insert(CLOCK.into(), account(SYSVAR, clock, false));

        // Cross the base / extension seams and the exact negative group seam.
        let (tick, spacing) = match case % 16 {
            0 => (-443635, 1i32),
            1 => (443635, 1),
            2 => (-1, 1),
            3 => (0, 1),
            4 => (-512 * 60, 1),
            5 => (512 * 60, 1),
            6 => (-1024 * 60, 1),
            _ => (
                (rng.next() % 800_000) as i32 - 400_000,
                1 + (rng.next() % 16) as i32,
            ),
        };
        let span = spacing * 60;
        let first = (tick.div_euclid(span) - 1).clamp(
            (-443636i32).div_euclid(span),
            443636i32.div_euclid(span) - 2,
        );
        let starts = [first * span, (first + 1) * span, (first + 2) * span];
        let cfg: PoolConfig = serde_json::from_value(json!({
            "id": pool, "protocol":PROFILE, "token0":mint0, "token1":mint1,
            "fee_numerator":123,"fee_denominator":1000000,"program_id":PROGRAM,
            "accounts":[pool,vault0,vault1,config,mint0,mint1,obs],
            "raydium_clmm":{"expected_programdata":PROGRAM_DATA,"expected_program_code_sha256":digest,
                "expected_deployed_slot":1,"expected_token_program_code_sha256":token_digest,
                "tick_array_starts":starts,"max_steps":200}
        })).unwrap();
        let chain: Chain = serde_json::from_value(json!({
            "key":"solana:mainnet","owner_service":"test-parser","assignment_version":1,
            "genesis_hash":key(20),"rpc_urls":[],"confirmation_tag":"finalized",
            "auto_reorg_window":32,"pools":[cfg]
        }))
        .unwrap();

        let trade_fee = match case % 16 {
            0 => 0,
            1 => 999_999,
            _ => (rng.next() % 1_000_000) as u32,
        };
        let protocol_fee = (rng.next() % 1_000_001) as u32;
        let fund_fee = (rng.next() % u64::from(1_000_001 - protocol_fee)) as u32;
        let mut config_data = vec![0; 117];
        put(&mut config_data, 0, [218, 244, 33, 104, 203, 203, 43, 111]);
        config_data[8] = cb;
        put(&mut config_data, 9, index.to_le_bytes());
        put(&mut config_data, 43, protocol_fee.to_le_bytes());
        put(&mut config_data, 47, trade_fee.to_le_bytes());
        put(&mut config_data, 51, (spacing as u16).to_le_bytes());
        put(&mut config_data, 53, fund_fee.to_le_bytes());
        accounts.insert(config.clone(), account(PROGRAM, config_data, false));

        let obs_index = (rng.next() % 100) as u16;
        let mut history = vec![0; 4483];
        put(&mut history, 0, [122, 174, 197, 53, 129, 9, 165, 132]);
        history[8] = 1;
        put(&mut history, 9, (epoch - 2).to_le_bytes());
        put(&mut history, 17, obs_index.to_le_bytes());
        put_key(&mut history, 19, &pool);
        let mut observations = Vec::new();
        for i in 0..100 {
            let block_timestamp = now as u32 - (100 + u32::from(obs_index) - i as u32) % 100;
            let tick_cumulative = rng.next() as i64;
            put(&mut history, 51 + i * 44, block_timestamp.to_le_bytes());
            put(&mut history, 55 + i * 44, tick_cumulative.to_le_bytes());
            observations.push(RaydiumCLMMObservation {
                block_timestamp,
                tick_cumulative,
            });
        }
        accounts.insert(obs.clone(), account(PROGRAM, history, false));

        let decimals = [(rng.next() % 19) as u8, (rng.next() % 19) as u8];
        let raw = [rng.edge(case), rng.edge(case + 3)];
        for (i, (mint, vault)) in [(&mint0, &vault0), (&mint1, &vault1)]
            .into_iter()
            .enumerate()
        {
            let mut m = vec![0; 82];
            m[44] = decimals[i];
            m[45] = 1;
            let mut v = vec![0; 165];
            put_key(&mut v, 0, mint);
            put_key(&mut v, 32, &pool);
            put(&mut v, 64, raw[i].to_le_bytes());
            v[108] = 1;
            accounts.insert(mint.clone(), account(TOKEN, m, false));
            accounts.insert(vault.clone(), account(TOKEN, v, false));
        }
        let mut bitmap = [0u64; 240];
        let mut arrays = Vec::new();
        for (i, start) in starts.into_iter().enumerate() {
            let first_valid = ((-443635 - start + spacing - 1) / spacing).max(0);
            let last_valid = ((443635 - start) / spacing).min(59);
            let active = first_valid <= last_valid && (i == 1 || rng.next() & 1 != 0);
            let (array, encoded) =
                tick_array(&pool, start, spacing, epoch - i as u64, active, &mut rng);
            if active {
                let (word, mask) = bit(start / span);
                bitmap[word] |= mask;
            }
            accounts.insert(array.address.clone(), encoded);
            arrays.push(array);
        }
        let mut ext = vec![0; 1832];
        put(&mut ext, 0, [60, 150, 36, 219, 97, 128, 139, 153]);
        put_key(&mut ext, 8, &pool);
        for (i, word) in bitmap[16..].iter().enumerate() {
            put(&mut ext, 40 + i * 8, word.to_le_bytes());
        }
        accounts.insert(extension.clone(), account(PROGRAM, ext, false));

        let sqrt = price(tick, &mut rng);
        let liquidity = rng.edge128(case);
        let growth = [rng.edge128(case + 1), rng.edge128(case + 2)];
        let fees = [
            rng.edge(case + 1),
            rng.edge(case + 2),
            rng.edge(case + 3),
            rng.edge(case + 4),
        ];
        let mode = (rng.next() % 3) as u8;
        let mut state = vec![0; 1544];
        put(&mut state, 0, [247, 237, 227, 245, 215, 195, 222, 70]);
        state[8] = bump;
        for (offset, address) in [
            (9, &config),
            (73, &mint0),
            (105, &mint1),
            (137, &vault0),
            (169, &vault1),
            (201, &obs),
        ] {
            put_key(&mut state, offset, address);
        }
        put(&mut state, 233, decimals);
        put(&mut state, 235, (spacing as u16).to_le_bytes());
        put(&mut state, 237, liquidity.to_le_bytes());
        put(&mut state, 253, sqrt.to_le_bytes());
        put(&mut state, 269, tick.to_le_bytes());
        put(&mut state, 277, growth[0].to_le_bytes());
        put(&mut state, 293, growth[1].to_le_bytes());
        put(&mut state, 309, fees[0].to_le_bytes());
        put(&mut state, 317, fees[1].to_le_bytes());
        state[390] = mode;
        for (i, word) in bitmap[..16].iter().enumerate() {
            put(&mut state, 904 + i * 8, word.to_le_bytes());
        }
        put(&mut state, 1064, fees[2].to_le_bytes());
        put(&mut state, 1072, fees[3].to_le_bytes());
        put(&mut state, 1080, open.to_le_bytes());
        put(&mut state, 1088, (epoch - 1).to_le_bytes());
        accounts.insert(pool.clone(), account(PROGRAM, state, false));

        let decode = |a: &Accounts| decode_raydium_clmm(&chain, &cfg, a, slot);
        let p = decode(&accounts).unwrap_or_else(|e| panic!("CLMM case {case}, tick {tick}: {e}"));
        assert_eq!(p.chain_key, "solana:mainnet");
        assert_eq!(p.pool_id, pool);
        assert_eq!(p.protocol, PROFILE);
        assert_eq!(p.token0, mint0);
        assert_eq!(p.token1, mint1);
        assert_eq!(p.token_behavior, "standard");
        assert_eq!(p.adapter_version, "raydium-clmm/6d7a0f82-spl-bitmap-1");
        assert_eq!(p.reserve0, Amount::default());
        assert_eq!(p.reserve1, Amount::default());
        assert_eq!(p.fee_numerator, u64::from(trade_fee));
        assert_eq!(p.fee_denominator, 1_000_000);
        let s = p.raydium_clmm.as_ref().unwrap();
        assert_eq!(s.program_id, PROGRAM);
        assert_eq!(s.programdata, PROGRAM_DATA);
        assert_eq!(s.program_code_sha256, digest);
        assert_eq!(s.deployed_slot, 1);
        assert_eq!(s.token_program_code_sha256, token_digest);
        assert_eq!(s.amm_config, config);
        assert_eq!(s.pool_bump, u32::from(bump));
        assert_eq!(s.vault0, vault0);
        assert_eq!(s.vault1, vault1);
        assert_eq!([s.raw_vault0, s.raw_vault1], raw, "CLMM case {case}");
        assert_eq!(
            [s.mint0_decimals, s.mint1_decimals],
            decimals.map(u32::from)
        );
        assert_eq!(s.bank_slot, slot);
        assert_eq!(s.bank_epoch, epoch);
        assert_eq!(s.bank_unix_timestamp, now);
        assert_eq!(s.open_time, open);
        assert_eq!(s.recent_epoch, epoch - 1);
        assert_eq!(s.trade_fee_rate, trade_fee);
        assert_eq!(s.protocol_fee_rate, protocol_fee);
        assert_eq!(s.fund_fee_rate, fund_fee);
        assert_eq!(s.collect_fee_on, u32::from(mode));
        assert_eq!(s.seed_index, 0);
        assert!(s.reward_infos.is_empty());
        assert!(s.dynamic_fee.is_none());
        assert_eq!(s.tick_spacing, spacing as u32);
        assert_eq!(s.sqrt_price_x64, Amount(sqrt.into()));
        assert_eq!(s.tick_current, tick);
        assert_eq!(s.liquidity, Amount(liquidity.into()));
        assert_eq!(s.fee_growth_global0, Amount(growth[0].into()));
        assert_eq!(s.fee_growth_global1, Amount(growth[1].into()));
        assert_eq!(
            [
                s.protocol_fees0,
                s.protocol_fees1,
                s.fund_fees0,
                s.fund_fees1
            ],
            fees
        );
        assert_eq!(s.max_steps, 200);
        assert_eq!(s.observation, obs);
        assert!(s.observation_initialized);
        assert_eq!(s.observation_index, u32::from(obs_index));
        assert_eq!(s.observation_recent_epoch, epoch - 2);
        assert_eq!(s.observations, observations);
        assert_eq!(s.bitmap, bitmap[..16]);
        let e = s.bitmap_extension.as_ref().unwrap();
        assert_eq!(e.address, extension);
        assert_eq!(e.positive, bitmap[16..128]);
        assert_eq!(e.negative, bitmap[128..]);
        assert_eq!(s.tick_arrays, arrays, "CLMM case {case}");
        valid += 1;

        if case < TRIALS {
            // Each edit starts with the exact set just decoded successfully.
            let mut check =
                |name, id: &str, expected: &str, edit: &mut dyn FnMut(&mut RpcAccount)| {
                    let original = accounts[id].clone();
                    edit(accounts.get_mut(id).unwrap());
                    let err = decode(&accounts).unwrap_err();
                    assert_eq!(err.0, expected, "CLMM {name}, case {case}");
                    accounts.insert(id.to_owned(), original);
                    *rejected.entry(name).or_insert(0usize) += 1;
                };
            let array = &arrays[rng.next() as usize % 3];
            let vault = if rng.next() & 1 == 0 {
                &vault0
            } else {
                &vault1
            };
            let account_id =
                [&pool, &array.address, &extension, &config, &obs][rng.next() as usize % 5];
            check("short", account_id, "ACCOUNT_OWNER_OR_LAYOUT", &mut |a| {
                a.data.truncate(a.data.len() - 1 - rng.next() as usize % 16)
            });
            check("long", account_id, "ACCOUNT_OWNER_OR_LAYOUT", &mut |a| {
                a.data.push(rng.next() as u8)
            });
            check(
                "discriminator",
                account_id,
                "PROGRAM_VERSION_UNSUPPORTED",
                &mut |a| rng.flip(&mut a.data[..8]),
            );
            check("owner", account_id, "ACCOUNT_OWNER_OR_LAYOUT", &mut |a| {
                a.owner = key(rng.next() as u8)
            });
            check("mint", vault, "POOL_ACCOUNT_IDENTITY", &mut |a| {
                rng.flip(&mut a.data[..32])
            });
            check("authority", vault, "POOL_ACCOUNT_IDENTITY", &mut |a| {
                rng.flip(&mut a.data[32..64])
            });
            check(
                "array pool",
                &array.address,
                "RAYCLMM_ARRAY_LAYOUT",
                &mut |a| rng.flip(&mut a.data[8..40]),
            );
            check("start", &array.address, "RAYCLMM_ARRAY_LAYOUT", &mut |a| {
                rng.flip(&mut a.data[40..44])
            });
            check(
                "extension pool",
                &extension,
                "POOL_ACCOUNT_IDENTITY",
                &mut |a| rng.flip(&mut a.data[8..40]),
            );
            check("clock", CLOCK, "CLOCK_CONTEXT_MISMATCH", &mut |a| {
                rng.flip(&mut a.data[..8])
            });
            let (word, mask) = bit(array.start_tick_index / span);
            let (id, offset) = if word < 16 {
                (&pool, 904 + 8 * word)
            } else {
                (&extension, 40 + 8 * (word - 16))
            };
            check("bitmap", id, "RAYCLMM_BITMAP_PROOF", &mut |a| {
                put(&mut a.data, offset, (bitmap[word] ^ mask).to_le_bytes())
            });
            check("fee", &config, "RAYCLMM_CONFIG_PARAMETERS", &mut |a| {
                put(&mut a.data, 47, 1_000_000u32.to_le_bytes())
            });
            let invalid = [0, 1, u128::MAX][case % 3];
            check("price", &pool, "RAYCLMM_PRICE_TICK", &mut |a| {
                put(&mut a.data, 253, invalid.to_le_bytes())
            });
            let invalid_tick = [-443637i32, 443636][case % 2];
            check("tick", &pool, "RAYCLMM_PRICE_TICK", &mut |a| {
                put(&mut a.data, 269, invalid_tick.to_le_bytes())
            });
        }
    }
    assert_eq!(valid, SAMPLES);
    assert_eq!(rejected.len(), 14);
    for (name, n) in rejected {
        assert_eq!(n, TRIALS, "CLMM {name}");
    }
}
