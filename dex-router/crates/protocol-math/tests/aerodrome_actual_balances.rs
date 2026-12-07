use num_bigint::BigUint;
use serde_json::Value;
use xone_domain::{stable::StableState, Amount, Pool};
use xone_protocol_math::{
    aerodrome::ACTUAL_OUTPUT_CAPACITY_LIMIT, exact_out::quote_exact_out, quote_exact_in,
};

fn set_raw(pool: &mut Pool, raw: &[BigUint; 2]) {
    let state = pool.stable.as_mut().unwrap();
    state.raw_balance0 = Some(Amount::checked(raw[0].clone()).unwrap());
    state.raw_balance1 = Some(Amount::checked(raw[1].clone()).unwrap());
}

fn unscaled_reserves(pool: &Pool) -> [BigUint; 2] {
    [pool.reserve0.0.clone(), pool.reserve1.0.clone()]
}

fn assert_synced(pool: &Pool, balances: &[BigUint; 2]) {
    assert_eq!(&unscaled_reserves(pool), balances);
    let [raw0, raw1] = pool.stable.as_ref().unwrap().raw_balances().unwrap();
    assert_eq!([&raw0.0, &raw1.0], [&balances[0], &balances[1]]);
    pool.validate().unwrap();
}

fn raw_post(
    reserves: &[BigUint; 2],
    raw: &[BigUint; 2],
    fee: u64,
    input: &BigUint,
    output: &BigUint,
    zero: bool,
) -> [BigUint; 2] {
    let (i, j) = if zero { (0, 1) } else { (1, 0) };
    let mut deposited = [raw[0].clone(), raw[1].clone()];
    deposited[i] += input;
    deposited[j] -= output;
    let mut expected = reserves.clone();
    expected[j] -= output;
    for side in 0..2 {
        assert!(
            deposited[side] > expected[side],
            "both sides should infer an input"
        );
        let inferred = &deposited[side] - &expected[side];
        let fee_amount = inferred * fee / 10_000u64;
        assert!(fee_amount > BigUint::from(0u8));
        deposited[side] -= fee_amount;
    }
    deposited
}

fn invariant(pool: &Pool, balances: &[BigUint; 2]) -> BigUint {
    if pool.protocol.ends_with("-volatile") {
        return &balances[0] * &balances[1];
    }
    let state = pool.stable.as_ref().unwrap();
    let wad = BigUint::from(1_000_000_000_000_000_000u64);
    let x = &balances[0] * &wad / &state.rate0.0;
    let y = &balances[1] * &wad / &state.rate1.0;
    (&x * &y / &wad) * ((&x * &x / &wad) + (&y * &y / &wad)) / wad
}

#[test]
fn real_balance_settlement_charges_both_sides_and_carries_forward_the_sync() {
    for (source, indices) in [
        (
            include_str!("../../../test/contracts/stable-quotes.json"),
            [1, 4, 37, 40],
        ),
        (
            include_str!("../../../test/contracts/velodrome-v2-quotes.json"),
            [4, 13, 112, 121],
        ),
    ] {
        let data: Value = serde_json::from_str(source).unwrap();
        for index in indices {
            let case = &data["cases"][index];
            let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
            let input: Amount = case["input"].as_str().unwrap().parse().unwrap();
            let zero = case["zero_for_one"].as_bool().unwrap();
            let legacy_quote = quote_exact_in(&pool, &input, zero).unwrap();
            let output = legacy_quote.amount_out;
            let reserves = unscaled_reserves(&pool);
            let raw = [
                &reserves[0] + &input.0 / 8u8,
                &reserves[1] + &output.0 / 8u8,
            ];
            set_raw(&mut pool, &raw);
            let state = pool.stable.as_ref().unwrap();
            let encoded = state.to_proto().unwrap();
            assert_eq!(&StableState::from_proto(encoded).unwrap(), state);

            let exact_in = quote_exact_in(&pool, &input, zero).unwrap();
            assert_eq!(exact_in.amount_out, output);
            assert_eq!(exact_in.consumed_in, input);
            assert_synced(
                &exact_in.next_pool,
                &raw_post(
                    &reserves,
                    &raw,
                    pool.fee_numerator,
                    &input.0,
                    &output.0,
                    zero,
                ),
            );

            let exact_out = quote_exact_out(&pool, &output, zero).unwrap();
            let gross = &exact_out.amount_in.0;
            assert!(gross > &BigUint::from(1u8) && gross < &input.0);
            assert_eq!(exact_out.amount_out, output);
            let after = raw_post(&reserves, &raw, pool.fee_numerator, gross, &output.0, zero);
            let one_less = raw_post(
                &reserves,
                &raw,
                pool.fee_numerator,
                &(gross - 1u8),
                &output.0,
                zero,
            );
            let before_k = invariant(&pool, &reserves);
            assert!(invariant(&pool, &after) >= before_k);
            assert!(invariant(&pool, &one_less) < before_k);
            assert_synced(&exact_out.next_pool, &after);

            let reverse_input = Amount::checked(&output.0 / 4u8).unwrap();
            let reverse_target = quote_exact_in(&exact_out.next_pool, &reverse_input, !zero)
                .unwrap()
                .amount_out;
            let reverse = quote_exact_out(&exact_out.next_pool, &reverse_target, !zero).unwrap();
            let [raw0, raw1] = reverse
                .next_pool
                .stable
                .as_ref()
                .unwrap()
                .raw_balances()
                .unwrap();
            assert_eq!(
                [raw0, raw1],
                [&reverse.next_pool.reserve0, &reverse.next_pool.reserve1]
            );
            assert_eq!(reverse.amount_out, reverse_target);
        }
    }
}

#[test]
fn actual_output_limit_rejects_the_requested_amount_without_hiding_state_errors() {
    let data: Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let case = &data["cases"][1];
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    let input: Amount = case["input"].as_str().unwrap().parse().unwrap();
    let output = quote_exact_in(&pool, &input, true).unwrap().amount_out;
    let actual_out = Amount::checked(&output.0 - 1u8).unwrap();
    let state = pool.stable.as_mut().unwrap();
    state.raw_balance0 = Some(pool.reserve0.clone());
    assert_eq!(pool.validate().unwrap_err().0, "STABLE_RAW_BALANCE_SCOPE");
    assert_eq!(
        pool.stable.as_ref().unwrap().to_proto().unwrap_err().0,
        "STABLE_RAW_BALANCE_SCOPE"
    );
    pool.stable.as_mut().unwrap().raw_balance1 = Some(actual_out.clone());
    assert_eq!(
        quote_exact_in(&pool, &input, true).unwrap_err().0,
        ACTUAL_OUTPUT_CAPACITY_LIMIT
    );
    assert_eq!(
        quote_exact_out(&pool, &actual_out, true).unwrap_err().0,
        ACTUAL_OUTPUT_CAPACITY_LIMIT
    );
    assert_eq!(
        quote_exact_out(&pool, &pool.reserve1, true).unwrap_err().0,
        ACTUAL_OUTPUT_CAPACITY_LIMIT
    );
    assert_eq!(
        quote_exact_out(&pool, &Amount::zero(), true).unwrap_err().0,
        "AERO_INPUT_PARAMETERS"
    );
    let mut message = pool.stable.as_ref().unwrap().to_proto().unwrap();
    message.raw_balance1 = None;
    assert_eq!(
        StableState::from_proto(message).unwrap_err().0,
        "STABLE_RAW_BALANCE_SCOPE"
    );
}
