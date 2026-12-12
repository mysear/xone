use xone_domain::{
    raydium::{RaydiumCPMMObservation, RaydiumCPMMObservationState, CPMM_OBSERVATION_COUNT},
    Amount, Pool,
};
use xone_protocol_math::{exact_out::quote_exact_out, quote_exact_in};
fn pool() -> Pool {
    let mut p: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json")).unwrap();
    p.reserve0 = "1000".parse().unwrap();
    p.reserve1 = "1000".parse().unwrap();
    let s = p.raydium_cpmm.as_mut().unwrap();
    s.raw_vault0 = 1000;
    s.raw_vault1 = 1000;
    s.protocol_fees0 = 0;
    s.protocol_fees1 = 0;
    s.fund_fees0 = 0;
    s.fund_fees1 = 0;
    s.creator_fees0 = 0;
    s.creator_fees1 = 0;
    s.creator_fee_enabled = false;
    p
}
#[test]
fn actual_raydium_ceil_fee_does_not_use_v2_output() {
    let p = pool();
    let q = quote_exact_in(&p, &"10".parse().unwrap(), true).unwrap();
    assert_eq!(q.amount_out.to_string(), "8");
    assert_eq!(q.next_pool.reserve0.to_string(), "1010");
    assert_eq!(q.next_pool.reserve1.to_string(), "992");
    assert_eq!(q.consumed_in.to_string(), "10");
    assert_eq!(q.remaining_in, Amount::zero());
    assert!(q.next_pool.v2.is_none());
}
#[test]
fn zero_combined_input_fee_preserves_original_none_branch() {
    let mut p = pool();
    p.fee_numerator = 0;
    p.raydium_cpmm.as_mut().unwrap().creator_fee_rate = 0;
    assert!(quote_exact_in(&p, &"10".parse().unwrap(), true).is_err());
    p.raydium_cpmm.as_mut().unwrap().creator_fee_on = 1;
    let q = quote_exact_in(&p, &"10".parse().unwrap(), false).unwrap();
    assert_eq!(q.amount_out.to_string(), "9");
}

#[test]
fn legacy_cpmm_accepts_zero_trade_fee_for_both_quote_modes() {
    use xone_domain::raydium::{LEGACY_ADAPTER, LEGACY_PROFILE};

    let mut pool = pool();
    pool.protocol = LEGACY_PROFILE.into();
    pool.adapter_version = LEGACY_ADAPTER.into();
    pool.fee_numerator = 0;
    let state = pool.raydium_cpmm.as_mut().unwrap();
    state.creator_fee_rate = 0;
    state.creator_fee_share_rate = 0;
    state.creator_fee_on = 0;
    let input = "10".parse().unwrap();
    let output = "9".parse().unwrap();
    for direction in [true, false] {
        let exact_in = quote_exact_in(&pool, &input, direction).unwrap();
        let exact_out = quote_exact_out(&pool, &output, direction).unwrap();
        assert_eq!(exact_in.amount_out, output);
        assert_eq!(exact_out.amount_in, input);
        assert_eq!(exact_out.next_pool, exact_in.next_pool);
    }
}
#[test]
fn spl_token_vault_overflow_cannot_report_a_full_swap() {
    let mut p = pool();
    let s = p.raydium_cpmm.as_mut().unwrap();
    s.raw_vault0 = u64::MAX;
    s.protocol_fees0 = u64::MAX - 1000;
    assert!(quote_exact_in(&p, &"10".parse().unwrap(), true).is_err());
    let p = pool();
    assert!(quote_exact_in(&p, &"18446744073709551616".parse().unwrap(), true).is_err());
}

fn observation_pool(legacy: bool) -> Pool {
    let mut pool = pool();
    let data = &mut *pool;
    let state = data.raydium_cpmm.as_mut().unwrap();
    if legacy {
        data.protocol = xone_domain::raydium::LEGACY_PROFILE.into();
        data.adapter_version = xone_domain::raydium::LEGACY_ADAPTER.into();
        state.creator_fee_rate = 0;
        state.creator_fee_share_rate = 0;
        state.creator_fee_on = 0;
    }
    state.observation = Some(RaydiumCPMMObservationState {
        initialized: false,
        index: 0,
        last_update_timestamp: 0,
        entries: vec![
            RaydiumCPMMObservation {
                block_timestamp: 0,
                cumulative_token_0_price_x32: Amount::zero(),
                cumulative_token_1_price_x32: Amount::zero(),
            };
            CPMM_OBSERVATION_COUNT
        ],
    });
    pool
}

#[test]
fn cpmm_both_quote_modes_initialize_observation_from_same_bank_clock() {
    for legacy in [true, false] {
        for direction in [true, false] {
            let pool = observation_pool(legacy);
            let state = pool.raydium_cpmm.as_ref().unwrap();
            let exact_in = quote_exact_in(&pool, &"100".parse().unwrap(), direction).unwrap();
            let exact_out = quote_exact_out(&pool, &exact_in.amount_out, direction).unwrap();
            for next_pool in [exact_in.next_pool, exact_out.next_pool] {
                let next = next_pool.raydium_cpmm.as_ref().unwrap();
                let observation = next.observation.as_ref().unwrap();
                assert!(observation.initialized);
                assert_eq!(observation.index, 0);
                assert_eq!(
                    observation.entries[0].block_timestamp,
                    state.bank_unix_timestamp
                );
                assert_eq!(
                    observation.entries[0].cumulative_token_0_price_x32,
                    Amount::zero()
                );
                assert_eq!(
                    observation.entries[0].cumulative_token_1_price_x32,
                    Amount::zero()
                );
                assert_eq!(
                    observation.last_update_timestamp,
                    if legacy { 0 } else { state.bank_unix_timestamp }
                );
                assert_eq!(next.recent_epoch, state.bank_epoch);
                assert_eq!(
                    xone_domain::raydium::RaydiumCPMMState::from_proto(next.to_proto().unwrap())
                        .unwrap(),
                    *next
                );
            }
            assert!(!state.observation.as_ref().unwrap().initialized);
        }
    }
}

#[test]
fn cpmm_oracle_rollover_accumulates_pre_swap_prices_in_token_order() {
    for legacy in [true, false] {
        let mut initial = observation_pool(legacy);
        let state = initial.raydium_cpmm.as_mut().unwrap();
        let time = state.bank_unix_timestamp;
        let original_time = time - 5;
        let observation = state.observation.as_mut().unwrap();
        observation.initialized = true;
        observation.index = 99;
        observation.entries[99] = RaydiumCPMMObservation {
            block_timestamp: original_time,
            cumulative_token_0_price_x32: Amount::checked((u128::MAX - 10).into()).unwrap(),
            cumulative_token_1_price_x32: Amount::checked(17u64.into()).unwrap(),
        };
        let first = quote_exact_in(&initial, &"100".parse().unwrap(), true).unwrap();
        let first_observation = first
            .next_pool
            .raydium_cpmm
            .as_ref()
            .unwrap()
            .observation
            .as_ref()
            .unwrap();
        let price = 1u128 << 32;
        let first_elapsed = if legacy { 0 } else { 5 };
        let expected0 = (u128::MAX - 10).wrapping_add(price * first_elapsed);
        let expected1 = 17 + price * first_elapsed;
        assert_eq!(first_observation.index, 99);
        assert_eq!(first_observation.entries[99].block_timestamp, original_time);
        assert_eq!(
            first_observation.entries[99].cumulative_token_0_price_x32,
            Amount::checked(expected0.into()).unwrap()
        );
        assert_eq!(
            first_observation.entries[99].cumulative_token_1_price_x32,
            Amount::checked(expected1.into()).unwrap()
        );
        assert_eq!(
            first_observation.last_update_timestamp,
            if legacy { 0 } else { time }
        );

        let mut second = quote_exact_out(&first.next_pool, &"30".parse().unwrap(), false)
            .unwrap()
            .next_pool;
        let state = second.raydium_cpmm.as_mut().unwrap();
        assert_eq!(state.observation.as_ref().unwrap(), first_observation);
        state.bank_unix_timestamp += 10;
        state.bank_epoch += 1;
        let new_epoch = state.bank_epoch;
        let (net0, net1) = state.net_reserves().unwrap();
        assert_ne!(net0, net1);
        let elapsed = if legacy { 15 } else { 10 };
        let next = quote_exact_out(&second, &"30".parse().unwrap(), false)
            .unwrap()
            .next_pool;
        let state = next.raydium_cpmm.as_ref().unwrap();
        let observation = state.observation.as_ref().unwrap();
        let price0 = (u128::from(net1) << 32) / u128::from(net0);
        let price1 = (u128::from(net0) << 32) / u128::from(net1);
        assert_eq!(state.recent_epoch, new_epoch);
        assert_eq!(observation.index, 0);
        assert_eq!(
            observation.last_update_timestamp,
            if legacy { 0 } else { time + 10 }
        );
        assert_eq!(observation.entries[0].block_timestamp, time + 10);
        assert_eq!(
            observation.entries[0].cumulative_token_0_price_x32,
            Amount::checked(expected0.wrapping_add(price0 * elapsed).into()).unwrap()
        );
        assert_eq!(
            observation.entries[0].cumulative_token_1_price_x32,
            Amount::checked(expected1.wrapping_add(price1 * elapsed).into()).unwrap()
        );
        assert_eq!(observation.entries[99], first_observation.entries[99]);
    }
}

#[test]
fn cpmm_oracle_overflow_rejects_the_swap_without_mutating_the_snapshot() {
    let mut pool = observation_pool(false);
    pool.reserve0 = Amount::checked(1u8.into()).unwrap();
    pool.reserve1 = Amount::checked(u64::MAX.into()).unwrap();
    let state = pool.raydium_cpmm.as_mut().unwrap();
    state.raw_vault0 = 1;
    state.raw_vault1 = u64::MAX;
    state.bank_unix_timestamp = i64::MAX as u64;
    state.observation.as_mut().unwrap().initialized = true;
    let original = pool.clone();
    assert_eq!(
        quote_exact_out(&pool, &"1".parse().unwrap(), true)
            .unwrap_err()
            .0,
        "RAYDIUM_OBSERVATION_OVERFLOW"
    );
    assert_eq!(pool, original);
}
