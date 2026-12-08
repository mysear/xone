use num_bigint::BigUint;
use num_traits::One;
use xone_domain::{
    v3::{V3State, V3SwapFeeState, V3TickFeeGrowth},
    Amount, Pool,
};
use xone_protocol_math::quote_exact_in;
fn pool() -> Pool {
    serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap()
}
#[test]
fn v3_uses_concentrated_liquidity_and_preserves_input() {
    for direction in [true, false] {
        let p = pool();
        let q = quote_exact_in(&p, &"10000".parse().unwrap(), direction).unwrap();
        assert_eq!(q.consumed_in.to_string(), "10000");
        assert_eq!(q.remaining_in, Amount::zero());
        assert!(q.amount_out > Amount::zero());
        assert_ne!(
            q.next_pool.v3.as_ref().unwrap().sqrt_price_x96,
            p.v3.unwrap().sqrt_price_x96
        );
    }
}

#[test]
fn uniswap_v3_carries_fee_growth_and_protocol_fees_through_a_reverse_swap() {
    let input: Amount = "20000000".parse().unwrap();
    let target: Amount = "18000000".parse().unwrap();
    let q128 = BigUint::one() << 128usize;
    let q256 = BigUint::one() << 256usize;
    for zero in [true, false] {
        let mut before = pool();
        let state = before.v3.as_mut().unwrap();
        state.fee_protocol = 0x74;
        state.swap_fees = Some(V3SwapFeeState {
            fee_growth_global0_x128: Amount(&q256 - 1u8),
            fee_growth_global1_x128: Amount(&q256 - 1u8),
            protocol_fees0: Amount(&q128 - 1u8),
            protocol_fees1: Amount(&q128 - 1u8),
            ticks: state
                .ticks
                .iter()
                .map(|entry| V3TickFeeGrowth {
                    tick: entry.tick,
                    fee_growth_outside0_x128: Amount::zero(),
                    fee_growth_outside1_x128: Amount::zero(),
                })
                .collect(),
        });
        let initial = state.clone();
        assert_eq!(
            V3State::from_proto(initial.to_proto().unwrap()).unwrap(),
            initial
        );
        let crossed = if zero { -120 } else { 120 };
        let index = initial
            .ticks
            .iter()
            .position(|tick| tick.tick == crossed)
            .unwrap();
        let first = quote_exact_in(&before, &input, zero).unwrap();
        let state = first.next_pool.v3.as_ref().unwrap();
        assert!(if zero {
            state.tick < crossed
        } else {
            state.tick >= crossed
        });
        let fees = state.swap_fees.as_ref().unwrap();
        if zero {
            assert!(fees.protocol_fees0.0 < &q128 - 1u8);
            assert_eq!(fees.protocol_fees1, Amount(&q128 - 1u8));
            assert_eq!(
                fees.ticks[index].fee_growth_outside1_x128,
                Amount(&q256 - 1u8)
            );
        } else {
            assert!(fees.protocol_fees1.0 < &q128 - 1u8);
            assert_eq!(fees.protocol_fees0, Amount(&q128 - 1u8));
            assert_eq!(
                fees.ticks[index].fee_growth_outside0_x128,
                Amount(&q256 - 1u8)
            );
        }
        let second =
            xone_protocol_math::exact_out::quote_exact_out(&first.next_pool, &target, !zero)
                .unwrap();
        let state_after = second.next_pool.v3.as_ref().unwrap();
        let after = state_after.swap_fees.as_ref().unwrap();
        let (global, outside, prior_outside) = if zero {
            (
                &after.fee_growth_global0_x128.0,
                &after.ticks[index].fee_growth_outside0_x128.0,
                &fees.ticks[index].fee_growth_outside0_x128.0,
            )
        } else {
            (
                &after.fee_growth_global1_x128.0,
                &after.ticks[index].fee_growth_outside1_x128.0,
                &fees.ticks[index].fee_growth_outside1_x128.0,
            )
        };
        assert_eq!((outside + prior_outside) % &q256, *global);
        assert_eq!(before.v3.unwrap(), initial);
    }
}
#[test]
fn v3_range_and_segment_limits_do_not_fake_full_input() {
    let p = pool();
    let mut limited = p.clone();
    limited.v3.as_mut().unwrap().max_steps = 1;
    assert!(quote_exact_in(&limited, &"100000000".parse().unwrap(), true).is_err());
    assert!(quote_exact_in(&p, &"1000000000000000".parse().unwrap(), false).is_err());
    let mut missing = p;
    missing.v3.as_mut().unwrap().ticks.pop();
    assert!(quote_exact_in(&missing, &"100".parse().unwrap(), true).is_err());
}

#[test]
fn avalanche_historical_v3_pool_matches_mined_swap() {
    let pool: Pool = serde_json::from_str(include_str!(
        "../../../test/contracts/avalanche-99661975-v3-state.json"
    ))
    .unwrap();
    let input: Amount = "206696".parse().unwrap();
    let output: Amount = "24911487507242034".parse().unwrap();
    assert_eq!(pool.v3.as_ref().unwrap().ticks.len(), 174);

    let exact_in = quote_exact_in(&pool, &input, false).unwrap();
    assert_eq!(exact_in.consumed_in, input);
    assert_eq!(exact_in.remaining_in, Amount::zero());
    assert_eq!(exact_in.amount_out, output);
    let after = exact_in.next_pool.v3.unwrap();
    assert_eq!(after.sqrt_price_x96.to_string(), "228158423763317694912794");
    assert_eq!(after.tick, -255169);
    assert_eq!(after.liquidity, pool.v3.as_ref().unwrap().liquidity);

    let exact_out = xone_protocol_math::v3::quote_exact_out(&pool, &output, false).unwrap();
    assert_eq!(exact_out.consumed_in, input);
    assert_eq!(exact_out.amount_out, output);
}

#[test]
fn official_sdk_integer_differential_all_cases() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-quotes.json")).unwrap();
    let mut passed = 0;
    for case in file["cases"].as_array().unwrap() {
        let p: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let input: Amount = case["input"].as_str().unwrap().parse().unwrap();
        let result = quote_exact_in(&p, &input, case["zero_for_one"].as_bool().unwrap());
        let expected = &case["expected"];
        if let Some(error) = expected["error"].as_str() {
            assert_eq!(result.unwrap_err().0, error, "{}", case["name"]);
        } else {
            let q = result.unwrap_or_else(|e| panic!("{}: {}", case["name"], e.0));
            let v = q.next_pool.v3.unwrap();
            assert_eq!(
                q.amount_out.to_string(),
                expected["amount_out"].as_str().unwrap(),
                "{} output",
                case["name"]
            );
            assert_eq!(q.consumed_in, input);
            assert_eq!(q.remaining_in, Amount::zero());
            assert_eq!(
                v.sqrt_price_x96.to_string(),
                expected["sqrt_price_x96"].as_str().unwrap(),
                "{} sqrt",
                case["name"]
            );
            assert_eq!(
                v.liquidity.to_string(),
                expected["liquidity"].as_str().unwrap(),
                "{} liquidity",
                case["name"]
            );
            assert_eq!(
                v.tick,
                i32::try_from(expected["tick"].as_i64().unwrap()).unwrap(),
                "{} tick",
                case["name"]
            );
        };
        passed += 1;
    }
    assert_eq!(passed, 264);
}
