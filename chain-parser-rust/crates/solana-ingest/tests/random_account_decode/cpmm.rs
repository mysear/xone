//! Raydium CP-Swap f4b9b263: PoolState, AmmConfig and the observation ring.
use super::*;
use xone_domain::raydium::{RaydiumCPMMObservation, RaydiumCPMMObservationState, RaydiumCPMMState};
use xone_domain::Amount;
use xone_solana_ingest::raydium::decode_raydium_cpmm;

const PROGRAM: &str = "CPMMoo8L3F4NbTegBCKVNunggL7H1ZpdTHKxQB5qKP1C";
const PD: &str = "DMawCQzbgNTmbzaESc7o6pvL1KAeetY8zA7jNpzntHhU";

fn observations(rng: &mut Rng, id: &str, now: u64) -> (Vec<u8>, RaydiumCPMMObservationState) {
    let index = (rng.next() % 100) as u16;
    let mut data = vec![0; 4075];
    put(&mut data, 0, [122, 174, 197, 53, 129, 9, 165, 132]);
    data[8] = 1;
    put(&mut data, 9, index.to_le_bytes());
    put_key(&mut data, 11, id);
    let mut entries = Vec::with_capacity(100);
    for i in 0..100 {
        let when = now - (100 + u64::from(index) - i as u64) % 100;
        let (x, y) = (rng.edge128(i), rng.edge128(i + 7));
        let offset = 43 + 40 * i;
        put(&mut data, offset, when.to_le_bytes());
        put(&mut data, offset + 8, x.to_le_bytes());
        put(&mut data, offset + 24, y.to_le_bytes());
        entries.push(RaydiumCPMMObservation {
            block_timestamp: when,
            cumulative_token_0_price_x32: Amount(x.into()),
            cumulative_token_1_price_x32: Amount(y.into()),
        });
    }
    put(&mut data, 4043, now.to_le_bytes());
    (
        data,
        RaydiumCPMMObservationState {
            initialized: true,
            index: index.into(),
            last_update_timestamp: now,
            entries,
        },
    )
}

#[test]
fn random_cpmm() {
    let mut rng = Rng(0xb5f9_d1c7_a208_1935);
    let mut counts = BTreeMap::new();
    let mut valid = 0;
    let (authority, bump) = pda(&[b"vault_and_lp_mint_auth_seed"], PROGRAM);
    for i in 0..SAMPLES {
        let mut bank = Bank::new(PROGRAM, PD, &mut rng, i);
        let id = key(1 + (rng.next() % 60) as u8);
        let mints = [
            key(64 + (rng.next() % 64) as u8),
            key(128 + (rng.next() % 126) as u8),
        ];
        let index = rng.next() as u16;
        let (config, cfg_bump) = pda(&[b"amm_config", &index.to_be_bytes()], PROGRAM);
        let pool_key = bytes(&id);
        let vaults = mints
            .each_ref()
            .map(|m| pda(&[b"pool_vault", &pool_key, &bytes(m)], PROGRAM).0);
        let observation = pda(&[b"observation", &pool_key], PROGRAM).0;
        let lp = pda(&[b"pool_lp_mint", &pool_key], PROGRAM).0;
        let trade = rng.edge(i) % 1_000_000;
        let p: PoolConfig = serde_json::from_value(json!({
            "id": id, "protocol":"raydium-cpmm-creator", "program_id":PROGRAM,
            "token0":mints[0], "token1":mints[1],
            "accounts":[id,vaults[0],vaults[1],config,mints[0],mints[1]],
            "fee_numerator":trade,"fee_denominator":1000000,
            "raydium_cpmm":{"expected_programdata":PD,"expected_program_code_sha256":hash(CODE),
                "expected_deployed_slot":50,"expected_token_program_code_sha256":hash(TOKEN_CODE),
                "capture_observation":true}
        }))
        .unwrap();

        let protocol = rng.next() % 1_000_001;
        let fund = rng.next() % (1_000_001 - protocol);
        let creator = rng.next() % 1_000_001;
        let share = rng.next() % 1_000_001;
        let mut cfg = vec![0; 236];
        put(&mut cfg, 0, [218, 244, 33, 104, 203, 203, 43, 111]);
        cfg[8] = cfg_bump;
        put(&mut cfg, 10, index.to_le_bytes());
        for (offset, value) in [
            (12, trade),
            (20, protocol),
            (28, fund),
            (108, creator),
            (116, share),
        ] {
            put(&mut cfg, offset, value.to_le_bytes());
        }
        bank.accounts
            .insert(config.clone(), account(PROGRAM, cfg, false));

        let mut data = vec![0; 637];
        put(&mut data, 0, [247, 237, 227, 245, 215, 195, 222, 70]);
        put_key(&mut data, 8, &config);
        put_key(&mut data, 136, &lp);
        put_key(&mut data, 296, &observation);
        data[328] = bump;
        data[330] = 9;
        let open = rng.next() % bank.now;
        let recent = bank.epoch.saturating_sub(rng.next() % 100);
        put(&mut data, 373, open.to_le_bytes());
        put(&mut data, 381, recent.to_le_bytes());
        let mode = (rng.next() % 3) as u8;
        let enabled = rng.next() & 1 == 1;
        data[389] = mode;
        data[390] = u8::from(enabled);
        let decimals = [rng.next() as u8, rng.next() as u8];
        // Keep at least one unit after subtracting the three independent fee ledgers.
        let raw = [rng.edge(i).max(1), rng.edge(i + 6).max(1)];
        let mut ledgers = [[0u64; 3]; 2];
        let mut reserves = raw;
        for j in 0..2 {
            put_key(&mut data, 72 + 32 * j, &vaults[j]);
            put_key(&mut data, 168 + 32 * j, &mints[j]);
            put_key(&mut data, 232 + 32 * j, TOKEN);
            data[331 + j] = decimals[j];
            bank.spl(&mints[j], &vaults[j], &authority, decimals[j], raw[j]);
            for (value, offset) in ledgers[j].iter_mut().zip([341, 357, 397]) {
                // Preserve one unit of net liquidity even at the u64::MAX edge.
                *value = rng.next() % reserves[j].saturating_sub(1).max(1);
                reserves[j] -= *value;
                put(&mut data, offset + 8 * j, value.to_le_bytes());
            }
        }
        bank.accounts
            .insert(id.clone(), account(PROGRAM, data, false));
        let (ring, expected) = observations(&mut rng, &id, bank.now);
        bank.accounts
            .insert(observation.clone(), account(PROGRAM, ring, false));

        let chain = finalized(&p);
        let decode = |accounts: &Accounts| decode_raydium_cpmm(&chain, &p, accounts, bank.slot);
        let pool = decode(&bank.accounts).unwrap_or_else(|e| panic!("CPMM sample {i}: {e:?}"));
        check_pair(&pool, &p, trade);
        assert_eq!(pool.adapter_version, "raydium-cpmm/f4b9b263-spl-1");
        assert_eq!(
            pool.reserve0.0,
            reserves[0].into(),
            "CPMM reserve0 sample {i}"
        );
        assert_eq!(
            pool.reserve1.0,
            reserves[1].into(),
            "CPMM reserve1 sample {i}"
        );
        let [[p0, f0, c0], [p1, f1, c1]] = ledgers;
        assert_eq!(
            pool.raydium_cpmm.as_ref().unwrap(),
            &RaydiumCPMMState {
                program_id: PROGRAM.into(),
                programdata: PD.into(),
                deployed_slot: 50,
                program_code_sha256: hash(CODE),
                token_program_code_sha256: hash(TOKEN_CODE),
                authority: authority.clone(),
                authority_bump: bump.into(),
                amm_config: config.clone(),
                vault0: vaults[0].clone(),
                vault1: vaults[1].clone(),
                raw_vault0: raw[0],
                raw_vault1: raw[1],
                protocol_fee_rate: protocol,
                fund_fee_rate: fund,
                creator_fee_rate: creator,
                creator_fee_share_rate: share,
                creator_fee_on: mode.into(),
                creator_fee_enabled: enabled,
                protocol_fees0: p0,
                protocol_fees1: p1,
                fund_fees0: f0,
                fund_fees1: f1,
                creator_fees0: c0,
                creator_fees1: c1,
                bank_slot: bank.slot,
                bank_unix_timestamp: bank.now,
                bank_epoch: bank.epoch,
                open_time: open,
                recent_epoch: recent,
                mint0_decimals: decimals[0].into(),
                mint1_decimals: decimals[1].into(),
                observation: Some(expected)
            },
            "CPMM sample {i}"
        );
        valid += 1;

        if i < TRIALS {
            let mut bad = Corruptions {
                accounts: &bank.accounts,
                decode: &decode,
                counts: &mut counts,
            };
            bad.common(&p, &mut rng, "PROGRAM_VERSION_UNSUPPORTED");
            bad.reject(
                "foreign observation",
                &observation,
                "RAYDIUM_OBSERVATION_STATE",
                |a| rng.flip(&mut a.data[11..43]),
            );
            bad.reject("fee range", &config, "RAYDIUM_FEE_RANGE", |a| {
                put(&mut a.data, 12, 1_000_000u64.to_le_bytes())
            });
            let owed = raw[0] - reserves[0];
            bad.reject("empty net", &vaults[0], "POOL_EMPTY_RESERVES", |a| {
                put(&mut a.data, 64, owed.to_le_bytes())
            });
            let zero_error = if owed == 0 {
                "POOL_EMPTY_RESERVES"
            } else {
                "RAYDIUM_RESERVE_UNDERFLOW"
            };
            bad.reject("zero raw", &vaults[0], zero_error, |a| {
                put(&mut a.data, 64, 0u64.to_le_bytes())
            });
            bad.reject("overflow", &id, "RAYDIUM_FEE_OVERFLOW", |a| {
                put(&mut a.data, 341, u64::MAX.to_le_bytes());
                put(&mut a.data, 357, 1u64.to_le_bytes());
            });
        }
    }
    assert_eq!(valid, SAMPLES);
    assert_eq!(counts.len(), 12);
    for (name, n) in counts {
        assert_eq!(n, TRIALS, "{name}");
    }
}
