//! Pump classic bonding curves with a native SOL side.
use super::{programs::*, *};
use xone_domain::Amount;

const PROGRAM: &str = "6EF8rrecthR5Dkzon8Nwu78hRvfCKubJ14M5uBEwF6P";
const FEES: &str = "pfeeUxB6jkeY1Hxd7CsFCAjcbHA9rWtchMGdZ6VojVZ";
const ASSOCIATED: &str = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
const SUPPLY: u64 = 1_000_000_000_000_000;
const RENT: u64 = 2_046_240;

// FeeConfig has two length-prefixed schedules. Exercise the inclusive market-cap
// threshold (on the boundary or one lamport short) and asymmetric fee splits.
fn tiers(rng: &mut Rng, market: u128) -> (RpcAccount, (u64, u64)) {
    let mut data = vec![0; 4097];
    put(&mut data, 0, [143, 52, 146, 187, 219, 123, 76, 155]);
    let low = (1 + rng.next() % 100, rng.next() % 30);
    let high = (101 + rng.next() % 100, 31 + rng.next() % 30);
    let threshold = market + u128::from(rng.next() & 1);
    put(&mut data, 65, 2u32.to_le_bytes());
    put(&mut data, 149, 1u32.to_le_bytes());
    for (offset, cap, (protocol, creator)) in [(69, 0, low), (109, threshold, high), (153, 0, low)]
    {
        put(&mut data, offset, cap.to_le_bytes());
        put(&mut data, offset + 24, protocol.to_le_bytes());
        put(&mut data, offset + 32, creator.to_le_bytes());
    }
    (
        account(FEES, data, false),
        if market < threshold { low } else { high },
    )
}

fn run_bonding_curve(seed: u64) {
    let (mut p, mut bank) = deployment("pump-bonding-decoder.json");
    let user = p.pump.as_ref().unwrap().user.clone();
    let global = pda(&[b"global"], PROGRAM).0;
    let fees = pda(&[b"fee_config", &bytes(PROGRAM)], FEES).0;
    let user_volume = pda(&[b"user_volume_accumulator", &bytes(&user)], PROGRAM).0;
    let global_volume = pda(&[b"global_volume_accumulator"], PROGRAM).0;
    let mut rng = Rng(seed);
    let mut valid = 0;
    let mut counts = [0; 7];
    for i in 0..16 {
        let slot = rng.edge(i + 10).max(458_921_440);
        let now = 1_700_000_000 + rng.next() % 100_000_000;
        let mint = key(1 + (rng.next() % 100) as u8);
        let id = pda(&[b"bonding-curve", &bytes(&mint)], PROGRAM).0;
        let vault = pda(&[&bytes(&id), &bytes(TOKEN), &bytes(&mint)], ASSOCIATED).0;
        let creator = key(101 + (rng.next() % 50) as u8);
        let creator_vault = pda(&[b"creator-vault", &bytes(&creator)], PROGRAM).0;
        let fee_recipient = key(151 + (rng.next() % 50) as u8);
        let buyback = key(201 + (rng.next() % 50) as u8);
        let tokens = rng.edge(i) % (SUPPLY + 1);
        // Reserve room for rent on the SOL account. At the upper bound both
        // virtual SOL and lamports reach u64::MAX without overflowing.
        let sol = rng.edge(i + 6).min(u64::MAX - RENT);
        let token_offset = rng.next() % SUPPLY + 1;
        let virtual_tokens = tokens + token_offset;
        let virtual_sol = sol + RENT;
        let market = u128::from(SUPPLY) * u128::from(virtual_sol) / u128::from(virtual_tokens);
        let (schedule, expected_fees) = tiers(&mut rng, market);

        let mut curve = vec![0; 166];
        put(&mut curve, 0, [23, 183, 248, 55, 96, 216, 172, 96]);
        put(&mut curve, 8, virtual_tokens.to_le_bytes());
        put(&mut curve, 16, virtual_sol.to_le_bytes());
        put(&mut curve, 24, tokens.to_le_bytes());
        put(&mut curve, 32, sol.to_le_bytes());
        put(&mut curve, 40, SUPPLY.to_le_bytes());
        curve[48] = u8::from(tokens == 0);
        put_key(&mut curve, 49, &creator);
        put(&mut curve, 142, RENT.to_le_bytes());
        let mut curve = account(PROGRAM, curve, false);
        curve.lamports = sol + RENT;

        let mut g = vec![0; 1088];
        put(&mut g, 0, [167, 232, 232, 177, 200, 108, 114, 127]);
        g[8] = 1;
        put_key(&mut g, 41, &fee_recipient);
        put(&mut g, 73, (SUPPLY + token_offset).to_le_bytes());
        put(&mut g, 81, RENT.to_le_bytes());
        put(&mut g, 89, SUPPLY.to_le_bytes());
        put(&mut g, 97, SUPPLY.to_le_bytes());
        put_key(&mut g, 741, &buyback);
        put(&mut g, 997, (rng.next() % 10001).to_le_bytes());
        let mut uv = vec![0; 137];
        put(&mut uv, 0, [86, 255, 112, 14, 102, 53, 154, 250]);
        put_key(&mut uv, 8, &user);
        let mut gv = vec![0; 640];
        put(&mut gv, 0, [202, 42, 246, 43, 142, 190, 30, 255]);

        p.id = id.clone();
        p.token0 = mint.clone();
        p.accounts.clear();
        bank.insert(CLOCK.into(), clock(slot, now));
        for (address, record) in [
            (&id, curve),
            (&mint, spl_mint(SUPPLY, 6)),
            (&vault, spl_vault(&mint, &id, tokens)),
            (&global, account(PROGRAM, g, false)),
            (&fees, schedule),
            (&creator_vault, account(SYSTEM, vec![], false)),
            (&fee_recipient, account(SYSTEM, vec![], false)),
            (&buyback, account(SYSTEM, vec![], false)),
            (&user_volume, account(PROGRAM, uv, false)),
            (&global_volume, account(PROGRAM, gv, false)),
        ] {
            p.accounts.push(address.clone());
            bank.insert(address.clone(), record);
        }
        p.accounts.sort();
        let chain = finalized(&p);
        let decode = |a: &Accounts| xone_solana_ingest::pump::decode(&chain, &p, a, slot);
        let pool = decode(&bank).unwrap_or_else(|e| panic!("curve {i}: {e}"));
        assert_eq!(pool.chain_key, chain.key);
        assert_eq!(pool.protocol, "pump-bonding-sol-classic");
        assert_eq!(pool.adapter_version, "pump-bonding/7a19affaa2c6-sol-1");
        assert_eq!(pool.token_behavior, "standard");
        assert_eq!(pool.pool_id, id);
        assert_eq!(pool.token0, mint);
        assert_eq!(pool.token1, "native:solana:sol");
        assert_eq!(pool.reserve0, Amount(tokens.into()));
        assert_eq!(pool.reserve1, Amount(sol.into()));
        assert_eq!((pool.fee_numerator, pool.fee_denominator), (0, 10_000));
        let state = pool.pump.as_ref().unwrap();
        assert_eq!((state.slot, state.timestamp), (slot, now));
        assert_eq!(state.user, user);
        assert_eq!(state.vault, vault);
        assert_eq!(state.creator_vault, creator_vault);
        assert_eq!(state.fee_recipient, fee_recipient);
        assert_eq!(state.buyback_recipient, buyback);
        assert_eq!(state.fee_rates(&pool).unwrap(), expected_fees);
        assert!(!state.derived);
        let cfg = p.pump.as_ref().unwrap();
        assert_eq!(state.programdata, cfg.expected_programdata);
        assert_eq!(state.deployed_slot, cfg.expected_deployed_slot);
        assert_eq!(state.program_code_sha256, cfg.expected_program_code_sha256);
        assert_eq!(state.fee_programdata, cfg.expected_fee_programdata);
        assert_eq!(state.fee_deployed_slot, cfg.expected_fee_deployed_slot);
        assert_eq!(
            state.fee_program_code_sha256,
            cfg.expected_fee_program_code_sha256
        );
        assert_eq!(
            state.token_program_code_sha256,
            cfg.expected_token_program_code_sha256
        );
        // PumpState stores virtual reserves, mint decimals and fee tiers as
        // account bytes. Compare every byte including padding and all metadata.
        assert_eq!(state.accounts.len(), p.accounts.len());
        for (actual, address) in state.accounts.iter().zip(&p.accounts) {
            assert_eq!(actual.address, *address);
            assert_eq!(actual.owner, bank[address].owner);
            assert_eq!(actual.lamports, bank[address].lamports);
            assert_eq!(actual.data, hex::encode(&bank[address].data));
        }
        valid += 1;
        if i < 4 {
            corrupt(
                &mut bank,
                &mut rng,
                &id,
                &vault,
                &decode,
                [
                    "PUMP_CURVE_LAYOUT",
                    "PUMP_CURVE_POLICY",
                    "PUMP_ACCOUNT_OWNER",
                    "PUMP_TOKEN_POLICY",
                    "PUMP_CLOCK",
                ],
                &mut counts,
            );
        }
        if i == 0 {
            reject(
                &mut bank,
                &id,
                |a| put(&mut a.data, 32, u64::MAX.to_le_bytes()),
                &decode,
                "PUMP_RESERVE_ACCOUNTING",
            );
            reject(
                &mut bank,
                &mint,
                |a| a.data[44] = 9,
                &decode,
                "PUMP_TOKEN_POLICY",
            );
            reject(
                &mut bank,
                &fees,
                |a| put(&mut a.data, 93, 10_000u64.to_le_bytes()),
                &decode,
                "PUMP_FEE_TIERS",
            );
        }
        for address in &p.accounts {
            bank.remove(address);
        }
    }
    assert_eq!(valid, 16);
    assert_eq!(counts, [4; 7]);
}

#[test]
fn bonding_curve_shard0() {
    run_bonding_curve(0x5075_6d70_4355_5256);
}
#[test]
fn bonding_curve_shard1() {
    run_bonding_curve(0x5075_6d70_4355_5257);
}
