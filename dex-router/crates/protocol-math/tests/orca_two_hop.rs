use xone_domain::{spl_token_2022::TransferFeeAccount, Amount, Pool};
use xone_protocol_math::{orca, orca_two_hop};

fn pools() -> (Pool, Pool) {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../test/contracts/orca-adaptive-token2022-wire.json"
    ))
    .unwrap();
    let first: Pool = serde_json::from_value(fixture["snapshot"]["pools"][0].clone()).unwrap();
    // Reuse the known price, liquidity and transfer-fee boundary with a
    // separate pool, a third mint, and distinct writable accounts.
    let key = |n| bs58::encode([n; 32]).into_string();
    let mut second = first.clone();
    second.pool_id = key(10);
    second.token0 = key(1);
    let data = &mut *second;
    let s = data.orca_whirlpool.as_mut().unwrap();
    let pool_key = [10; 32];
    let program = xone_domain::orca::PROGRAM_ID;
    s.oracle = xone_domain::meteora::pda(&[b"oracle", &pool_key], program).unwrap();
    s.vault0 = key(12);
    s.vault1 = key(13);
    // Reward mints may be shared, but their writable vaults belong to one pool.
    for (slot, reward) in s.reward_infos.iter_mut().enumerate() {
        if reward.initialized() {
            reward.vault = key(14 + slot as u8);
        }
    }
    s.adaptive.as_mut().unwrap().whirlpool = data.pool_id.clone();
    for array in &mut s.tick_arrays {
        array.address = xone_domain::meteora::pda(
            &[b"tick_array", &pool_key, array.start_tick_index.to_string().as_bytes()],
            program,
        ).unwrap();
    }
    let tokens = s.token_2022.as_mut().unwrap();
    for (i, token) in [&mut tokens.token0, &mut tokens.token1]
        .into_iter()
        .enumerate()
    {
        let mint = if i == 0 { &data.token0 } else { &data.token1 };
        let token = token.as_mut().unwrap();
        let mut data = hex::decode(&token.vault_data).unwrap();
        data[..32].copy_from_slice(&xone_domain::raydium::validate_pubkey(mint).unwrap());
        data[32..64].copy_from_slice(&[10; 32]);
        token.vault_data = hex::encode(data);
    }
    (first, second)
}

fn withheld_on_b(pool: &Pool) -> u64 {
    let state = pool.orca_whirlpool.as_ref().unwrap();
    let token = state.token_2022.as_ref().unwrap().token1.as_ref().unwrap();
    TransferFeeAccount::unpack(&hex::decode(&token.vault_data).unwrap())
        .unwrap()
        .withheld
}

#[test]
fn native_two_hop_prices_one_intermediate_transfer_and_preserves_vault_state() {
    let (mut first, mut second) = pools();
    for epoch in [831, 832] {
        first.orca_whirlpool.as_mut().unwrap().bank_epoch = epoch;
        second.orca_whirlpool.as_mut().unwrap().bank_epoch = epoch;
        for (one, two) in [(&first, &second), (&second, &first)] {
            let input = Amount(5000u64.into());
            let direct = orca_two_hop::quote_exact_in((one, true), (two, false), &input).unwrap();
            let sequential = orca::quote_exact_in(two, &direct.first.amount_out, false).unwrap();
            assert!(direct.second.amount_out > sequential.amount_out);
            assert_eq!(direct.first.consumed_in, input);
            for quote in [
                direct,
                orca_two_hop::quote_exact_out((one, true), (two, false), &Amount(3000u64.into()))
                    .unwrap(),
            ] {
                let expected_fee = (quote.intermediate_gross * if epoch == 831 { 300 } else { 50 })
                    .div_ceil(10_000)
                    .min(100);
                assert_eq!(quote.intermediate_fee, expected_fee);
                assert_eq!(withheld_on_b(&quote.first.next_pool), withheld_on_b(one));
                assert_eq!(
                    withheld_on_b(&quote.second.next_pool),
                    withheld_on_b(two) + expected_fee
                );
                assert_eq!(
                    quote.first.amount_out,
                    Amount((quote.intermediate_gross - expected_fee).into())
                );
                assert_eq!(
                    quote.second.consumed_in,
                    Amount(quote.intermediate_gross.into())
                );
            }
            let target = Amount(3000u64.into());
            let direct = orca_two_hop::quote_exact_out((one, true), (two, false), &target).unwrap();
            let sequential = orca::quote_exact_out(one, &direct.second.consumed_in, true).unwrap();
            assert_eq!(direct.second.amount_out, target);
            assert!(direct.first.consumed_in < sequential.consumed_in);
        }
    }
}

#[test]
fn native_two_hop_rejects_shared_writable_reward_vault() {
    let (first, mut second) = pools();
    orca_two_hop::validate_pair((&first, true), (&second, false)).unwrap();
    second.orca_whirlpool.as_mut().unwrap().reward_infos[0].vault =
        first.orca_whirlpool.as_ref().unwrap().reward_infos[0].vault.clone();
    assert_eq!(
        orca_two_hop::validate_pair((&first, true), (&second, false))
            .unwrap_err()
            .0,
        "ORCA_TWO_HOP_POOL_UNAVAILABLE"
    );
}

#[test]
fn native_two_hop_rejects_different_bank_or_intermediate_mint_evidence() {
    let (first, mut second) = pools();
    let input = Amount(5000u64.into());
    second.orca_whirlpool.as_mut().unwrap().bank_epoch += 1;
    assert_eq!(
        orca_two_hop::quote_exact_in((&first, true), (&second, false), &input)
            .unwrap_err()
            .0,
        "ORCA_TWO_HOP_BANK_MISMATCH"
    );
    let state = second.orca_whirlpool.as_mut().unwrap();
    state.bank_epoch -= 1;
    let intermediate = state.token_2022.as_mut().unwrap().token1.as_mut().unwrap();
    let mut data = hex::decode(&intermediate.mint_data).unwrap();
    data[250] ^= 1;
    intermediate.mint_data = hex::encode(data);
    assert_eq!(
        orca_two_hop::quote_exact_in((&first, true), (&second, false), &input)
            .unwrap_err()
            .0,
        "ORCA_TWO_HOP_INTERMEDIATE_MINT_MISMATCH"
    );
}
