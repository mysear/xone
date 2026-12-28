use super::{amount, fixture};
use xone_domain::{Amount, Pool, Result};
use xone_protocol_math::orca_two_hop as prod;

fn adaptive_base() -> Pool {
    static BASE: std::sync::OnceLock<Pool> = std::sync::OnceLock::new();
    BASE.get_or_init(|| {
        let f = fixture("orca-adaptive-token2022-wire");
        serde_json::from_value(f["snapshot"]["pools"][0].clone()).unwrap()
    })
    .clone()
}
fn pair_fixture() -> (Pool, Pool) {
    let p = adaptive_base();
    let mut q = p.clone();
    let mut bytes = bs58::decode(&p.pool_id).into_vec().unwrap();
    bytes[0] ^= 0x5a;
    q.pool_id = bs58::encode(bytes).into_string();
    q.token0 = bs58::encode([77u8; 32]).into_string();
    q.token1 = p.token1.clone();
    let id = bs58::decode(&q.pool_id).into_vec().unwrap();
    let qid = q.pool_id.clone();
    let s = q.orca_whirlpool.as_mut().unwrap();
    s.adaptive.as_mut().unwrap().whirlpool = qid;
    s.oracle = xone_domain::meteora::pda(&[b"oracle", &id], &s.program_id).unwrap();
    s.vault0 = bs58::encode([11u8; 32]).into_string();
    s.vault1 = bs58::encode([12u8; 32]).into_string();
    for (i, r) in s.reward_infos.iter_mut().enumerate() {
        if r.initialized() {
            r.vault = bs58::encode([13u8 + i as u8; 32]).into_string();
        }
    }
    for a in &mut s.tick_arrays {
        a.address = xone_domain::meteora::pda(
            &[
                b"tick_array",
                &id,
                a.start_tick_index.to_string().as_bytes(),
            ],
            &s.program_id,
        )
        .unwrap();
    }
    if let Some(tokens) = &mut s.token_2022 {
        if let Some(asset) = &mut tokens.token0 {
            let mut v = hex::decode(&asset.vault_data).unwrap();
            v[..32].copy_from_slice(&[77u8; 32]);
            v[32..64].copy_from_slice(&id);
            asset.vault_data = hex::encode(v);
        }
        if let Some(asset) = &mut tokens.token1 {
            let mut v = hex::decode(&asset.vault_data).unwrap();
            v[32..64].copy_from_slice(&id);
            asset.vault_data = hex::encode(v);
        }
    }
    (p, q)
}

fn bind_asset(
    asset: &mut xone_domain::orca_token_2022::OrcaToken2022Asset,
    mint: &str,
    pool: &str,
    balance: u64,
) {
    let mut v = hex::decode(&asset.vault_data).unwrap();
    v[..32].copy_from_slice(&bs58::decode(mint).into_vec().unwrap());
    v[32..64].copy_from_slice(&bs58::decode(pool).into_vec().unwrap());
    v[64..72].copy_from_slice(&balance.to_le_bytes());
    asset.vault_data = hex::encode(v);
}

fn oriented_pair(first_a: bool, second_a: bool) -> (Pool, Pool) {
    let p = adaptive_base();
    let mut q = p.clone();
    let mut bytes = bs58::decode(&p.pool_id).into_vec().unwrap();
    bytes[0] ^= 0x5a ^ u8::from(first_a) ^ (u8::from(second_a) << 1);
    q.pool_id = bs58::encode(bytes).into_string();
    let ps = p.orca_whirlpool.as_ref().unwrap();
    let intermediate_side = !first_a;
    let external_side = first_a;
    let intermediate_mint = if intermediate_side {
        p.token0.clone()
    } else {
        p.token1.clone()
    };
    let external_mint = bs58::encode([if second_a { 255u8 } else { 1u8 }; 32]).into_string();
    if second_a {
        q.token0 = intermediate_mint.clone();
        q.token1 = external_mint.clone();
    } else {
        q.token0 = external_mint.clone();
        q.token1 = intermediate_mint.clone();
    }
    let qid = q.pool_id.clone();
    let qs = q.orca_whirlpool.as_mut().unwrap();
    let source_asset = |side: bool| {
        if side {
            ps.token_2022.as_ref().unwrap().token0.clone()
        } else {
            ps.token_2022.as_ref().unwrap().token1.clone()
        }
    };
    let source_balance = |side: bool| if side { ps.raw_vault0 } else { ps.raw_vault1 };
    let source_decimals = |side: bool| {
        if side {
            ps.mint0_decimals
        } else {
            ps.mint1_decimals
        }
    };
    let mut q0 = source_asset(if second_a {
        intermediate_side
    } else {
        external_side
    })
    .unwrap();
    let mut q1 = source_asset(if second_a {
        external_side
    } else {
        intermediate_side
    })
    .unwrap();
    bind_asset(
        &mut q0,
        if second_a {
            &intermediate_mint
        } else {
            &external_mint
        },
        &qid,
        source_balance(if second_a {
            intermediate_side
        } else {
            external_side
        }),
    );
    bind_asset(
        &mut q1,
        if second_a {
            &external_mint
        } else {
            &intermediate_mint
        },
        &qid,
        source_balance(if second_a {
            external_side
        } else {
            intermediate_side
        }),
    );
    let t = qs.token_2022.as_mut().unwrap();
    t.token0 = Some(q0);
    t.token1 = Some(q1);
    qs.raw_vault0 = source_balance(if second_a {
        intermediate_side
    } else {
        external_side
    });
    qs.raw_vault1 = source_balance(if second_a {
        external_side
    } else {
        intermediate_side
    });
    qs.mint0_decimals = source_decimals(if second_a {
        intermediate_side
    } else {
        external_side
    });
    qs.mint1_decimals = source_decimals(if second_a {
        external_side
    } else {
        intermediate_side
    });
    let id = bs58::decode(&qid).into_vec().unwrap();
    qs.adaptive.as_mut().unwrap().whirlpool = qid.clone();
    qs.oracle = xone_domain::meteora::pda(&[b"oracle", &id], &qs.program_id).unwrap();
    qs.vault0 = bs58::encode([11u8; 32]).into_string();
    qs.vault1 = bs58::encode([12u8; 32]).into_string();
    for (i, r) in qs.reward_infos.iter_mut().enumerate() {
        if r.initialized() {
            r.vault = bs58::encode([13u8 + i as u8; 32]).into_string();
        }
    }
    for a in &mut qs.tick_arrays {
        a.address = xone_domain::meteora::pda(
            &[
                b"tick_array",
                &id,
                a.start_tick_index.to_string().as_bytes(),
            ],
            &qs.program_id,
        )
        .unwrap();
    }
    (p, q)
}

fn set_fee(asset: &mut xone_domain::orca_token_2022::OrcaToken2022Asset, bps: u16, cap: u64) {
    let mut m = hex::decode(&asset.mint_data).unwrap();
    m[242..250].copy_from_slice(&0u64.to_le_bytes());
    m[260..268].copy_from_slice(&0u64.to_le_bytes());
    for o in [250usize, 268] {
        m[o..o + 8].copy_from_slice(&cap.to_le_bytes());
        m[o + 8..o + 10].copy_from_slice(&bps.to_le_bytes());
    }
    asset.mint_data = hex::encode(m);
}

fn set_source_fee(pool: &mut Pool, side: bool, bps: u16, cap: u64) {
    let s = pool.orca_whirlpool.as_mut().unwrap();
    set_fee(
        if side {
            s.token_2022.as_mut().unwrap().token0.as_mut().unwrap()
        } else {
            s.token_2022.as_mut().unwrap().token1.as_mut().unwrap()
        },
        bps,
        cap,
    );
}

fn randomize_pair(
    first: &mut Pool,
    second: &mut Pool,
    first_left: bool,
    second_left: bool,
    rng: &mut super::Rng,
) {
    let slot = 1_000 + rng.range(0, 2_000_000);
    let epoch = rng.range(0, 900);
    let timestamp = 1_793_000_000 + rng.range(0, 100_000);
    for (pool, left) in [(&mut *first, first_left), (&mut *second, second_left)] {
        let fee_rate = rng.range(0, 60_000);
        pool.fee_numerator = fee_rate;
        pool.fee_denominator = 1_000_000;
        let s = pool.orca_whirlpool.as_mut().unwrap();
        s.bank_slot = slot;
        s.bank_epoch = epoch;
        s.bank_unix_timestamp = timestamp;
        s.fee_rate = u32::try_from(fee_rate).unwrap();
        s.protocol_fee_rate = u32::try_from(rng.range(0, 2_500)).unwrap();
        s.raw_vault0 = rng.log(1_000_000_000_000, 10_000_000_000_000);
        s.raw_vault1 = rng.log(1_000_000_000_000, 10_000_000_000_000);
        let candidates: &[i32] = if left {
            &[-64, 0, 64, 128]
        } else {
            &[-128, -64, 0, 64]
        };
        let current = candidates[rng.range(0, candidates.len() as u64 - 1) as usize];
        s.tick_current_index = current;
        super::randomize_ticks(s, current, left, rng);
        let lower = super::price(false, current);
        let upper = super::price(false, current + 1);
        s.sqrt_price_x64 = if rng.bit() {
            amount(lower)
        } else {
            amount(lower + (upper - lower) * u128::from(rng.range(0, 1_000)) / 1_000)
        };
        let base_liq = rng.log(10_000_000_000, 1_000_000_000_000);
        let mut cumulative = 0i128;
        let active: Vec<bool> = s.reward_infos.iter().map(|r| r.initialized()).collect();
        for a in &mut s.tick_arrays {
            for t in &mut a.ticks {
                let gross = rng.log(100_000_000, 10_000_000_000);
                let magnitude = rng.range(1, gross.min(100_000_000));
                let net = if rng.bit() {
                    i128::from(magnitude)
                } else {
                    -i128::from(magnitude)
                };
                t.liquidity_gross = amount(gross);
                t.liquidity_net = net.to_string();
                t.fee_growth_outside0 = amount(rng.wide());
                t.fee_growth_outside1 = amount(rng.wide());
                for (i, g) in t.reward_growths_outside.iter_mut().enumerate() {
                    *g = if active.get(i).copied().unwrap_or(false) {
                        amount(rng.wide())
                    } else {
                        Amount::zero()
                    };
                }
                if t.tick <= current {
                    cumulative += net;
                }
            }
        }
        s.liquidity = amount((i128::from(base_liq) + cumulative).max(10_000_000) as u128);
        s.fee_growth_global0 = amount(rng.wide());
        s.fee_growth_global1 = amount(rng.wide());
        s.reward_last_updated_timestamp = timestamp.saturating_sub(rng.range(0, 10_000));
        if let Some(tokens) = &mut s.token_2022 {
            for (asset, balance) in [
                (&mut tokens.token0, s.raw_vault0),
                (&mut tokens.token1, s.raw_vault1),
            ] {
                if let Some(asset) = asset {
                    let mut bytes = hex::decode(&asset.vault_data).unwrap();
                    bytes[64..72].copy_from_slice(&balance.to_le_bytes());
                    asset.vault_data = hex::encode(bytes);
                }
            }
        }
    }
    first.validate().unwrap();
    second.validate().unwrap();
}

fn check_two_hop(expected: Result<prod::TwoHopSwap>, actual: Result<prod::TwoHopSwap>) -> bool {
    match (expected, actual) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.intermediate_gross, b.intermediate_gross);
            assert_eq!(a.intermediate_fee, b.intermediate_fee);
            for (x, y) in [(&a.first, &b.first), (&a.second, &b.second)] {
                assert_eq!(x.consumed_in, y.consumed_in);
                assert_eq!(x.amount_out, y.amount_out);
                assert_eq!(x.remaining_in, y.remaining_in);
                assert_eq!(x.next_pool, y.next_pool);
            }
            true
        }
        (Err(a), Err(b)) => {
            assert_eq!(a, b);
            false
        }
        (a, b) => panic!("two-hop one-sided result expected={a:?} actual={b:?}"),
    }
}
fn crossed_initialized(before: &Pool, after: &Pool) -> bool {
    let a = super::state(before);
    let b = super::state(after);
    if a.tick_current_index == b.tick_current_index {
        return false;
    }
    let lo = a.tick_current_index.min(b.tick_current_index);
    let hi = a.tick_current_index.max(b.tick_current_index);
    a.tick_arrays
        .iter()
        .flat_map(|array| &array.ticks)
        .any(|tick| (lo..=hi).contains(&tick.tick))
}
#[test]
fn reward_kernels_and_native_orca_corpus_are_calibrated() {
    super::calibrated();
}
#[test]
fn true_random_reward_lifecycle_and_crossings() {
    let mut rng = super::Rng(0x7b5d_3a91);
    let mut counts = [0usize; 3];
    for i in 0..150 {
        let f = fixture("solana-advanced/orca-rewards");
        let mut p: Pool = serde_json::from_value(f["base_pool"].clone()).unwrap();
        let s = p.orca_whirlpool.as_mut().unwrap();
        s.bank_unix_timestamp = 1_793_000_000 + rng.range(0, 1000);
        s.reward_last_updated_timestamp = s.bank_unix_timestamp - rng.range(0, 1000);
        let n = (i % 3) as usize;
        for (j, r) in s.reward_infos.iter_mut().enumerate() {
            if j <= n {
                if r.mint == super::ZERO {
                    r.mint = bs58::encode([40u8 + j as u8; 32]).into_string();
                    r.vault = bs58::encode([50u8 + j as u8; 32]).into_string();
                }
                r.emissions_per_second_x64 = amount(rng.wide());
                r.growth_global_x64 = amount(rng.wide());
            } else {
                r.mint = "11111111111111111111111111111111".into();
                r.vault = "11111111111111111111111111111111".into();
                r.emissions_per_second_x64 = Amount::zero();
                r.growth_global_x64 = Amount::zero();
            }
        }
        for a in &mut s.tick_arrays {
            for t in &mut a.ticks {
                for (j, g) in t.reward_growths_outside.iter_mut().enumerate() {
                    if j > n {
                        *g = Amount::zero();
                    }
                }
            }
        }
        let expected = {
            let mut x = s.clone();
            super::accrue(&mut x).unwrap();
            x
        };
        let before = p.clone();
        let mut actual = before.clone();
        xone_protocol_math::orca::update_rewards(actual.orca_whirlpool.as_mut().unwrap()).unwrap();
        assert_eq!(
            actual.orca_whirlpool.as_ref().unwrap().reward_infos,
            expected.reward_infos
        );
        assert_eq!(
            actual
                .orca_whirlpool
                .as_ref()
                .unwrap()
                .reward_last_updated_timestamp,
            expected.reward_last_updated_timestamp
        );
        counts[n] += 1;
    }
    eprintln!("Orca reward lifecycle counts={counts:?}");
    assert_eq!(counts, [50, 50, 50]);
}
fn two_hop_token2022_orientation(first_a: bool, second_a: bool, seed_offset: u64) {
    let mut rng = super::Rng(0x52a1_9d77u64.wrapping_add(seed_offset));
    let mut counts = [0usize; 2];
    let mut modes = [true, false];
    modes.swap(0, rng.range(0, 1) as usize);
    for exact_in in modes {
        let mode = usize::from(!exact_in);
        let mut success = 0usize;
        let mut crossed = 0usize;
        let sample_count = 105;
        for sample in 0..sample_count {
            let (mut first, mut second) = oriented_pair(first_a, second_a);
            randomize_pair(&mut first, &mut second, first_a, second_a, &mut rng);
            let profile = sample % 3;
            let (bps, cap) = match profile {
                0 => (0, 0),
                1 => (
                    u16::try_from(rng.range(1, 9500)).unwrap(),
                    rng.range(1, 300),
                ),
                _ => (
                    u16::try_from(rng.range(1, 9500)).unwrap(),
                    1_000_000_000_000u64,
                ),
            };
            set_source_fee(&mut first, true, bps, cap);
            set_source_fee(&mut first, false, bps, cap);
            set_source_fee(&mut second, true, bps, cap);
            set_source_fee(&mut second, false, bps, cap);
            let epoch = rng.range(0, 900);
            first.orca_whirlpool.as_mut().unwrap().bank_epoch = epoch;
            second.orca_whirlpool.as_mut().unwrap().bank_epoch = epoch;
            let liq = u64::try_from(&first.orca_whirlpool.as_ref().unwrap().liquidity.0).unwrap();
            let n = amount(if sample == 0 {
                1
            } else if exact_in {
                match sample % 4 {
                    1 => (liq / 600).max(2),
                    2 => (liq / 400).max(3),
                    _ => (liq / 400).saturating_add(rng.range(0, (liq / 600).max(1))),
                }
            } else {
                match sample % 4 {
                    1 => (liq / 1_000).max(2),
                    2 => (liq / 600).max(3),
                    _ => (liq / 600).saturating_add(rng.range(0, (liq / 1_000).max(1))),
                }
            });
            let expected = super::route(&first, &second, first_a, second_a, exact_in, &n);
            let actual = if exact_in {
                prod::quote_exact_in((&first, first_a), (&second, second_a), &n)
            } else {
                prod::quote_exact_out((&first, first_a), (&second, second_a), &n)
            };
            let did_cross = actual.as_ref().is_ok_and(|q| {
                crossed_initialized(&first, &q.first.next_pool)
                    || crossed_initialized(&second, &q.second.next_pool)
            });
            if check_two_hop(expected, actual) {
                success += 1;
                if did_cross {
                    crossed += 1;
                }
            }
        }
        counts[mode] = success;
        eprintln!(
            "two-hop orientation={first_a}/{second_a} exact_in={exact_in} success={success} crossed={crossed}"
        );
        assert!(
            success >= 100,
            "orientation={first_a}/{second_a} exact_in={exact_in} successes={success}"
        );
        assert!(
            crossed >= 30,
            "orientation={first_a}/{second_a} exact_in={exact_in} crossed={crossed}"
        );
    }
    eprintln!("Orca route random successes orientation={first_a}/{second_a} [in,out]={counts:?}");
}

#[test]
fn two_hop_token2022_transfer_fee_random_true_true() {
    two_hop_token2022_orientation(true, true, 0);
}

#[test]
fn two_hop_token2022_transfer_fee_random_true_false() {
    two_hop_token2022_orientation(true, false, 1);
}

#[test]
fn two_hop_token2022_transfer_fee_random_false_true() {
    two_hop_token2022_orientation(false, true, 2);
}

#[test]
fn two_hop_token2022_transfer_fee_random_false_false() {
    two_hop_token2022_orientation(false, false, 3);
}

#[test]
fn two_hop_rejects_mismatched_bank_and_mint() {
    let (first, mut second) = pair_fixture();
    second.orca_whirlpool.as_mut().unwrap().bank_epoch += 1;
    let r = prod::validate_pair((&first, true), (&second, false));
    assert_eq!(r.unwrap_err().0, "ORCA_TWO_HOP_BANK_MISMATCH");
    second.orca_whirlpool.as_mut().unwrap().bank_epoch -= 1;
    let asset = second
        .orca_whirlpool
        .as_mut()
        .unwrap()
        .token_2022
        .as_mut()
        .unwrap()
        .token1
        .as_mut()
        .unwrap();
    let mut mint = hex::decode(&asset.mint_data).unwrap();
    mint[250] ^= 1;
    asset.mint_data = hex::encode(mint);
    let r = prod::validate_pair((&first, true), (&second, false));
    assert_eq!(r.unwrap_err().0, "ORCA_TWO_HOP_INTERMEDIATE_MINT_MISMATCH");
}

#[test]
fn orca_continuous_random_groups_preserve_full_state_across_time() {
    let mut rng = super::super::Rng(0x4a19_83f0);
    let mut groups = 0usize;
    let mut trades = 0usize;
    let mut crossed_groups = 0usize;
    for _ in 0..100 {
        let initial_left = rng.bit();
        let mut pool = super::random_pool(&mut rng, false, true, initial_left, 0);
        {
            let state = pool.orca_whirlpool.as_mut().unwrap();
            state.bank_slot += rng.range(0, 10_000);
            state.bank_unix_timestamp += rng.range(0, 10_000);
            state.reward_last_updated_timestamp = state
                .bank_unix_timestamp
                .saturating_sub(rng.range(0, 1_000));
        }
        let count = 4 + rng.range(0, 2) as usize;
        let mut modes = Vec::with_capacity(count);
        // The first direction is chosen independently before the pool is
        // built, so the generated pool has initialized liquidity immediately
        // on the first trade's side.  Remaining directions and all modes stay
        // random and are shuffled below.
        modes.push((initial_left, rng.bit()));
        for _ in 1..count {
            modes.push((rng.bit(), rng.bit()));
        }
        for i in (2..modes.len()).rev() {
            let j = rng.range(0, i as u64) as usize;
            let j = 1 + (j % (i - 1));
            modes.swap(i, j);
        }
        for (step_index, (left, exact_in)) in modes.into_iter().enumerate() {
            let state = pool.orca_whirlpool.as_mut().unwrap();
            state.bank_slot += 1;
            state.bank_unix_timestamp += 1 + rng.range(0, 20);
            let liq = u64::try_from(&state.liquidity.0).unwrap();
            let input = amount(if step_index == 0 {
                (liq / 20).max(20)
            } else {
                rng.log(10, (liq / 2_000).max(20))
            });
            let before = pool.clone();
            let reference =
                super::model(&pool, left, exact_in, &input, &mut super::Audit::default())
                    .unwrap_or_else(|e| panic!("Orca continuous reference rejected: {e}"));
            let actual = if exact_in {
                xone_protocol_math::orca::quote_exact_in(&pool, &input, left)
            } else {
                xone_protocol_math::orca::quote_exact_out(&pool, &input, left)
            }
            .unwrap_or_else(|e| panic!("Orca continuous production rejected: {e}"));
            assert_eq!(reference.amount_out, actual.amount_out);
            assert_eq!(reference.consumed_in, actual.consumed_in);
            assert_eq!(reference.remaining_in, actual.remaining_in);
            assert_eq!(reference.next_pool, actual.next_pool);
            if crossed_initialized(&before, &actual.next_pool) {
                crossed_groups += 1;
            }
            pool = actual.next_pool;
            trades += 1;
        }
        groups += 1;
    }
    eprintln!("Orca continuous groups={groups}, trades={trades}");
    assert_eq!(groups, 100);
    assert!(trades >= 400);
    eprintln!("Orca continuous groups crossing initialized ticks={crossed_groups}");
    assert!(crossed_groups >= 100);
}

#[test]
fn random_reward_crossings_match_u128_wrap() {
    let mut rng = super::Rng(0xa91e_7721);
    for active in 1..=3 {
        for _ in 0..50 {
            let f = fixture("solana-advanced/orca-rewards");
            let mut s: xone_domain::orca::OrcaWhirlpoolState =
                serde_json::from_value(f["base_pool"]["orca_whirlpool"].clone()).unwrap();
            for (i, r) in s.reward_infos.iter_mut().enumerate() {
                if i < active {
                    r.growth_global_x64 = amount(rng.wide());
                } else {
                    r.mint = super::ZERO.into();
                    r.vault = super::ZERO.into();
                    r.growth_global_x64 = Amount::zero();
                    r.emissions_per_second_x64 = Amount::zero();
                }
            }
            let mut outside = (0..3).map(|_| amount(rng.wide())).collect::<Vec<_>>();
            let mut expected = outside.clone();
            super::cross(&s.reward_infos, &mut expected).unwrap();
            xone_protocol_math::orca::cross_reward_growths(&s.reward_infos, &mut outside).unwrap();
            assert_eq!(outside, expected);
        }
    }
    eprintln!("Orca reward crossing samples per active-slot profile=[50,50,50]");
}

#[test]
fn reward_bearing_random_swaps_full_state_all_modes_and_directions() {
    let mut rng = super::Rng(0x18c4_5a77);
    let base: Pool =
        serde_json::from_value(fixture("solana-advanced/orca-rewards")["base_pool"].clone())
            .unwrap();
    let mut scenarios = vec![(true, true), (true, false), (false, true), (false, false)];
    for i in (1..scenarios.len()).rev() {
        scenarios.swap(i, rng.range(0, i as u64) as usize);
    }
    let mut counts = [[0usize; 2]; 2];
    for (left, exact_in) in scenarios {
        for _ in 0..100 {
            let mut pool = base.clone();
            let s = pool.orca_whirlpool.as_mut().unwrap();
            s.bank_slot += rng.range(0, 10_000);
            s.bank_unix_timestamp += rng.range(0, 10_000);
            s.reward_last_updated_timestamp =
                s.bank_unix_timestamp.saturating_sub(rng.range(0, 1_000));
            s.liquidity = amount(rng.log(10_000_000_000, 1_000_000_000_000));
            s.raw_vault0 = 1_000_000_000_000_000;
            s.raw_vault1 = 1_000_000_000_000_000;
            let input = amount(rng.log(1_000, 100_000));
            let reference =
                super::model(&pool, left, exact_in, &input, &mut super::Audit::default())
                    .unwrap_or_else(|e| panic!("reward swap reference rejected: {e}"));
            let actual = if exact_in {
                xone_protocol_math::orca::quote_exact_in(&pool, &input, left)
            } else {
                xone_protocol_math::orca::quote_exact_out(&pool, &input, left)
            }
            .unwrap_or_else(|e| panic!("reward swap production rejected: {e}"));
            assert_eq!(reference.amount_out, actual.amount_out);
            assert_eq!(reference.consumed_in, actual.consumed_in);
            assert_eq!(reference.remaining_in, actual.remaining_in);
            assert_eq!(reference.next_pool, actual.next_pool);
            counts[usize::from(left)][usize::from(!exact_in)] += 1;
        }
    }
    eprintln!("Orca reward swap cells={counts:?}");
    assert!(counts.iter().flatten().all(|n| *n >= 100));
}

fn orca_random_pool_matrix_case(adaptive: bool, rewards: bool) {
    let seed = 0x6f31_2c95u64
        .wrapping_add(u64::from(adaptive) << 1)
        .wrapping_add(u64::from(rewards));
    let mut rng = super::Rng(seed);
    let mut counts = [[[0usize; 3]; 2]; 2];
    for left in [false, true] {
        for exact_in in [false, true] {
            let mut success = 0usize;
            let mut crossed_one = 0usize;
            let mut crossed_two = 0usize;
            let mut attempts = 0usize;
            while success < 100 && attempts < 2_000 {
                attempts += 1;
                let pool = super::random_pool(
                    &mut rng,
                    adaptive,
                    rewards,
                    left,
                    u8::try_from(attempts % 8).unwrap(),
                );
                let liq =
                    u64::try_from(&pool.orca_whirlpool.as_ref().unwrap().liquidity.0).unwrap();
                let size = if attempts == 1 {
                    1
                } else {
                    match attempts % 4 {
                        1 => (liq / 50).max(2),
                        2 => (liq / 20).max(3),
                        _ => (liq / 20).saturating_add(rng.range(0, (liq / 30).max(1))),
                    }
                };
                let n = super::amount(size);
                let mut audit = super::Audit::default();
                let expected = super::model(&pool, left, exact_in, &n, &mut audit);
                let actual = if exact_in {
                    xone_protocol_math::orca::quote_exact_in(&pool, &n, left)
                } else {
                    xone_protocol_math::orca::quote_exact_out(&pool, &n, left)
                };
                let ok = super::check_swap(expected, actual).is_ok();
                if ok {
                    success += 1;
                    let crossed = audit.crossed.len();
                    if crossed >= 1 {
                        crossed_one += 1;
                    }
                    if crossed >= 2 {
                        crossed_two += 1;
                    }
                }
            }
            let cell = &mut counts[usize::from(left)][usize::from(!exact_in)];
            cell[0] = success;
            cell[1] = crossed_one;
            cell[2] = crossed_two;
            eprintln!(
                        "orca matrix adaptive={adaptive} rewards={rewards} left={left} exact_in={exact_in} success={success} crossed1={crossed_one} crossed2={crossed_two} attempts={attempts}"
                    );
            assert!(success >= 100);
            assert!(crossed_one >= 50);
            assert!(crossed_two >= 30);
        }
    }
    eprintln!("Orca random matrix counts={counts:?}");
}

#[test]
fn orca_random_pool_matrix_static_without_rewards() {
    orca_random_pool_matrix_case(false, false);
}

#[test]
fn orca_random_pool_matrix_static_with_rewards() {
    orca_random_pool_matrix_case(false, true);
}

#[test]
fn orca_random_pool_matrix_adaptive_without_rewards() {
    orca_random_pool_matrix_case(true, false);
}

#[test]
fn orca_random_pool_matrix_adaptive_with_rewards() {
    orca_random_pool_matrix_case(true, true);
}

#[test]
fn orca_adaptive_random_filter_decay_and_accumulator_boundaries() {
    let mut rng = super::Rng(0x913a_77e1);
    let mut counts = [[0usize; 2]; 2];
    let mut boundary_counts = [0usize; 6];
    let mut core_counts = [0usize; 3]; // outside, inside, crossing
    for left in [false, true] {
        for exact_in in [false, true] {
            for boundary in 0..6u8 {
                let mut successes = 0usize;
                let mut attempts = 0usize;
                while successes < 30 && attempts < 600 {
                    attempts += 1;
                    let pool =
                        super::random_pool(&mut rng, true, boundary % 2 == 0, left, boundary);
                    let liq =
                        u64::try_from(&pool.orca_whirlpool.as_ref().unwrap().liquidity.0).unwrap();
                    let n = super::amount(if exact_in {
                        if attempts % 4 == 0 {
                            1
                        } else {
                            rng.log(1, (liq / 20).max(3))
                        }
                    } else {
                        (liq / 50).max(3)
                    });
                    let mut audit = super::Audit::default();
                    let expected = super::model(&pool, left, exact_in, &n, &mut audit);
                    let actual = if exact_in {
                        xone_protocol_math::orca::quote_exact_in(&pool, &n, left)
                    } else {
                        xone_protocol_math::orca::quote_exact_out(&pool, &n, left)
                    };
                    if super::check_swap(expected, actual).is_ok() {
                        successes += 1;
                        boundary_counts[boundary as usize] += 1;
                        if let Some(a) = &pool.orca_whirlpool.as_ref().unwrap().adaptive {
                            let distance = (a.max_volatility_accumulator - a.volatility_reference)
                                .div_ceil(10_000) as i32;
                            let lower = a.tick_group_index_reference - distance;
                            let upper = a.tick_group_index_reference + distance;
                            let mut inside = false;
                            let mut outside = false;
                            for tick in &audit.crossed {
                                if (lower..=upper)
                                    .contains(&tick.div_euclid(a.tick_group_size as i32))
                                {
                                    inside = true;
                                } else {
                                    outside = true;
                                }
                            }
                            core_counts[usize::from(inside && outside) * 2
                                + usize::from(inside && !outside)] += 1;
                        }
                    }
                }
                assert!(
                    successes >= 30,
                    "adaptive boundary={boundary} left={left} exact_in={exact_in} successes={successes}"
                );
            }
            counts[usize::from(left)][usize::from(!exact_in)] = 180;
        }
    }
    eprintln!(
        "Orca adaptive filter/decay boundary counts={counts:?} per-boundary={boundary_counts:?} cap={}; core [outside,inside,crossing]={core_counts:?}",
        boundary_counts[5]
    );
    assert!(boundary_counts.iter().all(|n| *n >= 30));
    assert!(boundary_counts[5] >= 30, "volatility cap samples");
    assert!(core_counts.iter().all(|n| *n >= 30));
}
