//! Independent DLMM pair, oracle and bin-array writer.
use super::{programs::*, *};
use xone_domain::Amount;

const PROGRAM: &str = "LBUZKhRxPF3XUpBCjp4YzTKgLccjZhTSDM9YuVaPwxo";
const ARRAY_SIZE: usize = 10_136;

fn disc(name: &[u8]) -> [u8; 8] {
    let mut h = Sha256::new();
    h.update(b"account:");
    h.update(name);
    h.finalize()[..8].try_into().unwrap()
}

fn price(id: i32, step: u16) -> u128 {
    if id == 0 {
        return 1u128 << 64;
    }
    let base = (1u128 << 64) + u128::from(step) * (1u128 << 64) / 10_000;
    let mut squared = u128::MAX / base;
    let mut result = 1u128 << 64;
    for bit in 0..19 {
        if id.unsigned_abs() & (1 << bit) != 0 {
            result = (result * squared) >> 64;
        }
        if bit != 18 {
            squared = (squared * squared) >> 64;
        }
    }
    if id > 0 {
        u128::MAX / result
    } else {
        result
    }
}

fn run_dlmm_pair_and_bins(seed: u64) {
    let (template, shared) = deployment("meteora-mm.json");
    let mut rng = Rng(seed);
    let mut valid = 0;
    let mut corruption_counts = [0usize; 7];
    let mut array_counts = [0usize; 2];
    for i in 0..16 {
        let mut p = template.clone();
        p.protocol = "meteora-dlmm-mm".into();
        p.program_id = PROGRAM.into();
        p.token0 = key(11 + (i as u8 % 80));
        p.token1 = "So11111111111111111111111111111111111111112".into();
        let step: u16 = 1 + (rng.next() % 400) as u16;
        // SPL balances are u64 on this profile. Keep reserves non-empty while
        // retaining the explicit zero/one/near-2^63/max boundary stream.
        let x = rng.edge(i).max(10);
        let y = rng.edge(i + 5).clamp(10, u64::MAX - 2_039_280);
        let (pair_seed, bump) = {
            let a = bytes(&p.token0);
            let b = bytes(&p.token1);
            let (lo, hi) = if a < b { (&a, &b) } else { (&b, &a) };
            pda(&[lo, hi, &step.to_le_bytes(), &[0, 0]], PROGRAM)
        };
        p.id = pair_seed.clone();
        let v0 = pda(&[&bytes(&p.id), &bytes(&p.token0)], PROGRAM).0;
        let v1 = pda(&[&bytes(&p.id), &bytes(&p.token1)], PROGRAM).0;
        let oracle_id = pda(&[b"oracle", &bytes(&p.id)], PROGRAM).0;
        let active = (rng.next() % 139) as i32 - 69;
        let base = active.div_euclid(70) as i64;
        let array_indices = [base, base + 1];
        p.meteora.as_mut().unwrap().bin_array_indices = array_indices.to_vec();
        let a0 = pda(
            &[b"bin_array", &bytes(&p.id), &array_indices[0].to_le_bytes()],
            PROGRAM,
        )
        .0;
        let a1 = pda(
            &[b"bin_array", &bytes(&p.id), &array_indices[1].to_le_bytes()],
            PROGRAM,
        )
        .0;
        p.accounts = vec![
            p.id.clone(),
            v0.clone(),
            v1.clone(),
            p.token0.clone(),
            p.token1.clone(),
            oracle_id.clone(),
            a0.clone(),
            a1.clone(),
        ];

        let base_fee_bps = 25u16 + (rng.next() % 200) as u16;
        let max_volatility_bps = 30u16 + (rng.next() % 500) as u16;
        let dynamic_fee_factor = 10_000u32 + (rng.next() % 50_000) as u32;
        let mut pair = vec![0; 904];
        put(&mut pair, 0, disc(b"LbPair"));
        pair[34] = 0;
        pair[35] = 1;
        pair[36] = 0;
        pair[73..75].copy_from_slice(&step.to_le_bytes());
        put(&mut pair, 80, step.to_le_bytes());
        put(&mut pair, 84, 0u16.to_le_bytes());
        pair[83] = 1;
        put(&mut pair, 10, base_fee_bps.to_le_bytes());
        put(&mut pair, 12, 10_000u16.to_le_bytes());
        put(&mut pair, 14, max_volatility_bps.to_le_bytes());
        put(&mut pair, 20, dynamic_fee_factor.to_le_bytes());
        put(&mut pair, 24, (active - 2).to_le_bytes());
        put(&mut pair, 28, (active + 2).to_le_bytes());
        put(&mut pair, 76, active.to_le_bytes());
        put(&mut pair, 56, 1_700_000_000i64.to_le_bytes());
        put_key(&mut pair, 88, &p.token0);
        put_key(&mut pair, 120, &p.token1);
        put_key(&mut pair, 152, &v0);
        put_key(&mut pair, 184, &v1);
        put_key(&mut pair, 552, &oracle_id);
        for index in array_indices {
            let bit = (index + 512) as usize;
            let offset = 584 + (bit / 64) * 8;
            let word = u64::from_le_bytes(pair[offset..offset + 8].try_into().unwrap())
                | (1u64 << (bit % 64));
            put(&mut pair, offset, word.to_le_bytes());
        }
        pair[72] = bump;
        let mut oracle = vec![0; 64];
        put(&mut oracle, 0, disc(b"Oracle"));
        put(&mut oracle, 8, 0u64.to_le_bytes());
        put(&mut oracle, 16, 1u64.to_le_bytes());
        put(&mut oracle, 24, 1u64.to_le_bytes());
        put(&mut oracle, 48, 1_700_000_000i64.to_le_bytes());
        put(&mut oracle, 56, 1_700_000_000i64.to_le_bytes());
        let cap_x = (x / 8).clamp(1, 1_000);
        let cap_y = (y / 8).clamp(1, 1_000);
        let arr = |index: i64, _live: Option<(u64, u64)>| {
            let mut d = vec![0; ARRAY_SIZE];
            put(&mut d, 0, disc(b"BinArray"));
            put(&mut d, 8, index.to_le_bytes());
            d[16] = 1;
            put_key(&mut d, 24, &p.id);
            let local = active - (index * 70) as i32;
            for j in [local - 1, local, local + 1] {
                if !(0..70).contains(&j) {
                    continue;
                }
                let o = 56 + j as usize * 144;
                let id = index as i32 * 70 + j;
                let salt = (id as i64 as u64).wrapping_mul(0x9e37_79b9) ^ index as u64;
                let xx: u64 = if id >= active { 1 + salt % cap_x } else { 0 };
                let yy: u64 = if id <= active {
                    1 + salt.rotate_left(17) % cap_y
                } else {
                    0
                };
                put(&mut d, o, xx.to_le_bytes());
                put(&mut d, o + 8, yy.to_le_bytes());
                put(&mut d, o + 16, price(id, step).to_le_bytes());
                put(&mut d, o + 32, 1u128.to_le_bytes());
            }
            d
        };
        let mut bank = shared.clone();
        bank.insert(CLOCK.into(), clock(2_000_000_000 + i as u64, 1_700_000_000));
        bank.insert(p.id.clone(), account(PROGRAM, pair, false));
        bank.insert(p.token0.clone(), spl_mint(1_000_000_000, 6));
        bank.insert(p.token1.clone(), spl_mint(1_000_000_000, 9));
        let av0 = spl_vault(&p.token0, &p.id, x);
        let mut av1 = spl_vault(&p.token1, &p.id, y);
        av1.data[109..113].copy_from_slice(&1u32.to_le_bytes());
        av1.data[113..121].copy_from_slice(&2_039_280u64.to_le_bytes());
        av1.lamports = y.saturating_add(2_039_280);
        bank.insert(v0.clone(), av0);
        bank.insert(v1.clone(), av1);
        bank.insert(oracle_id.clone(), account(PROGRAM, oracle, false));
        bank.insert(
            a0.clone(),
            account(PROGRAM, arr(array_indices[0], None), false),
        );
        bank.insert(
            a1.clone(),
            account(PROGRAM, arr(array_indices[1], None), false),
        );
        let chain = finalized(&p);
        let slot = 2_000_000_000 + i as u64;
        let decode = |a: &Accounts| xone_solana_ingest::meteora::decode(&chain, &p, a, slot);
        let pool = decode(&bank).unwrap_or_else(|e| panic!("dlmm sample {i}: {e}"));
        assert_eq!(pool.pool_id, p.id);
        assert_eq!(pool.token0, p.token0);
        assert_eq!(pool.token1, p.token1);
        assert_eq!(pool.reserve0, Amount(x.into()));
        assert_eq!(pool.reserve1, Amount(y.into()));
        assert_eq!(
            (pool.fee_numerator, pool.fee_denominator),
            (0, 1_000_000_000)
        );
        let s = pool.meteora.as_ref().unwrap();
        assert_eq!(
            (s.slot, s.timestamp, s.raw_vault0, s.raw_vault1),
            (slot, 1_700_000_000, x, y)
        );
        assert_eq!(s.bin_arrays.len(), 2);
        assert_eq!(s.bin_arrays[0].index, array_indices[0]);
        assert_eq!(s.bin_arrays[1].index, array_indices[1]);
        assert!(x >= 10 && y >= 10);
        let pair_raw = s.pair().unwrap();
        assert!(s.array_initialized(&pair_raw, array_indices[0]).unwrap());
        assert!(s.array_initialized(&pair_raw, array_indices[1]).unwrap());
        let expected_internal = vec![
            p.id.clone(),
            p.meteora.as_ref().unwrap().expected_programdata.clone(),
            PROGRAM.into(),
            p.token0.clone(),
            p.token1.clone(),
            v0.clone(),
            v1.clone(),
            oracle_id.clone(),
            a0.clone(),
            a1.clone(),
        ];
        assert_eq!(s.internal_accounts(&pool).unwrap(), expected_internal);
        for array in &s.bin_arrays {
            let raw = hex::decode(&array.data).unwrap();
            for j in 0..70usize {
                let o = 56 + j * 144;
                let id = array.index * 70 + j as i64;
                let xx = u64::from_le_bytes(raw[o..o + 8].try_into().unwrap());
                let yy = u64::from_le_bytes(raw[o + 8..o + 16].try_into().unwrap());
                let cached = u128::from_le_bytes(raw[o + 16..o + 32].try_into().unwrap());
                if xx != 0 || yy != 0 {
                    assert_eq!(cached, price(id as i32, step));
                    assert_eq!(
                        xone_domain::meteora::bin_price(id as i32, step).unwrap(),
                        cached
                    );
                    assert!(id as i32 >= active - 2 && id as i32 <= active + 2);
                }
            }
        }
        assert!(base_fee_bps > 0 && max_volatility_bps > 0 && dynamic_fee_factor > 0);
        assert_eq!(s.pair_data, hex::encode(&bank[&p.id].data));
        assert_eq!(s.oracle_data, hex::encode(&bank[&oracle_id].data));
        assert_eq!(s.raw_vault0, x);
        assert_eq!(s.raw_vault1, y);
        for (array, address) in s.bin_arrays.iter().zip([&a0, &a1]) {
            assert_eq!(array.data, hex::encode(&bank[address].data));
        }
        valid += 1;
        if i < 4 {
            let target_array = if rng.next() & 1 == 0 { &a0 } else { &a1 };
            corrupt(
                &mut bank,
                &mut rng,
                &p.id,
                &v0,
                &decode,
                [
                    "METEORA_ACCOUNT_LAYOUT",
                    "METEORA_DEPENDENCY_IDENTITY",
                    "METEORA_ACCOUNT_LAYOUT",
                    "METEORA_TOKEN_POLICY",
                    "METEORA_CLOCK",
                ],
                &mut corruption_counts,
            );
            reject(
                &mut bank,
                target_array,
                |a| put_key(&mut a.data, 24, &key((rng.next() % 255) as u8)),
                &decode,
                "METEORA_ARRAY_LAYOUT",
            );
            array_counts[0] += 1;
            reject(
                &mut bank,
                target_array,
                |a| put(&mut a.data, 8, 7i64.to_le_bytes()),
                &decode,
                "METEORA_ARRAY_LAYOUT",
            );
            array_counts[1] += 1;
        }
    }
    assert_eq!(valid, 16);
    assert_eq!(corruption_counts, [4; 7]);
    assert_eq!(array_counts, [4; 2]);
}

#[test]
fn dlmm_pair_and_bins_shard0() {
    run_dlmm_pair_and_bins(0x004d_4554_454f_5241);
}
#[test]
fn dlmm_pair_and_bins_shard1() {
    run_dlmm_pair_and_bins(0x5075_6d70_4355_5257);
}
