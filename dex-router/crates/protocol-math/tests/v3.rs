use num_bigint::BigUint;
use num_traits::One;
use xone_domain::{
    scope_hash,
    v3::{
        V3State, V3SwapFeeState, V3TickFeeGrowth, PANCAKE_V3_BSC_FACTORY,
        PANCAKE_V3_BSC_FACTORY_SHA256,
    },
    v3_oracle::{V3OracleObservation, V3OracleState, V3TickOracle},
    Amount, BlockRef, Pool, SnapshotRef, SCHEMA_VERSION,
};
use xone_protocol_math::quote_exact_in;
fn pool() -> Pool {
    serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap()
}

fn pool_with_oracle() -> Pool {
    let mut pool = pool();
    let v3 = pool.v3.as_mut().unwrap();
    let modulus = BigUint::one() << 160usize;
    v3.oracle = Some(V3OracleState {
        bank_unix_timestamp: (1u64 << 32) + 1,
        observation_index: 1,
        observation_cardinality: 2,
        observation_cardinality_next: 4,
        latest_observation: V3OracleObservation {
            block_timestamp: u32::MAX - 6,
            tick_cumulative: (-(1i64 << 55) + 3).to_string(),
            seconds_per_liquidity_cumulative_x128: Amount(&modulus - 2u8),
        },
        ticks: v3
            .ticks
            .iter()
            .map(|tick| V3TickOracle {
                tick: tick.tick,
                tick_cumulative_outside: "20".into(),
                seconds_per_liquidity_outside_x128: Amount(&modulus - 5u8),
                seconds_outside: u32::MAX - 7,
            })
            .collect(),
    });
    pool
}

fn pancake_bsc_with_swap_state() -> Pool {
    let mut pool = pool_with_oracle();
    pool.chain_key = "evm:56".into();
    pool.protocol = "pancake-v3".into();
    pool.adapter_version = "pancake-v3/core-1".into();
    let v3 = pool.v3.as_mut().unwrap();
    v3.factory = PANCAKE_V3_BSC_FACTORY.into();
    v3.factory_code_sha256 = PANCAKE_V3_BSC_FACTORY_SHA256.into();
    v3.fee_protocol = (3400 << 16) | 3200;
    v3.swap_fees = Some(V3SwapFeeState {
        fee_growth_global0_x128: Amount::zero(),
        fee_growth_global1_x128: Amount::zero(),
        protocol_fees0: Amount::zero(),
        protocol_fees1: Amount::zero(),
        ticks: v3
            .ticks
            .iter()
            .map(|tick| V3TickFeeGrowth {
                tick: tick.tick,
                fee_growth_outside0_x128: Amount::zero(),
                fee_growth_outside1_x128: Amount::zero(),
            })
            .collect(),
    });
    pool
}

#[test]
fn pancake_v3_bsc_charges_directional_protocol_fees_and_replays_the_oracle() {
    use xone_protocol_math::v3::{
        quote_exact_in_with_trace, quote_exact_out_with_trace, V3StepTrace,
    };

    let mut before = pancake_bsc_with_swap_state();
    let mut thin = before.clone();
    let state = thin.v3.as_mut().unwrap();
    state.swap_fees = None;
    state.oracle = None;
    let input = "20000000".parse().unwrap();
    let output = "18000000".parse().unwrap();
    let (thin_in, left) = quote_exact_in_with_trace(&thin, &input, true).unwrap();
    let (thin_out, right) = quote_exact_out_with_trace(&thin_in.next_pool, &output, false).unwrap();
    let ledger = |steps: &[V3StepTrace], rate: u32| -> (Amount, Amount) {
        let mut protocol = BigUint::default();
        let mut growth = BigUint::default();
        for step in steps {
            let cut = &step.fee_amount * rate / 10000u32;
            if step.liquidity.bits() != 0 {
                growth += ((&step.fee_amount - &cut) << 128usize) / &step.liquidity;
            }
            protocol += cut;
        }
        (Amount(protocol), Amount(growth))
    };
    let (fee0, growth0) = ledger(&left, 3200);
    let (fee1, growth1) = ledger(&right, 3400);
    assert!(fee0 > Amount::zero() && fee1 > Amount::zero());
    assert!(left.iter().any(|step| step.crossed_tick == Some(-120)));
    assert!(right.iter().any(|step| step.crossed_tick == Some(-120)));
    let first = quote_exact_in(&before, &input, true).unwrap();
    assert_eq!(first.amount_out, thin_in.amount_out);
    let first_state = first.next_pool.v3.as_ref().unwrap();
    let fees = first_state.swap_fees.as_ref().unwrap();
    assert_eq!(fees.protocol_fees0, fee0);
    assert_eq!(fees.protocol_fees1, Amount::zero());
    assert_eq!(fees.fee_growth_global0_x128, growth0);
    let first_oracle = first_state.oracle.as_ref().unwrap();
    assert_eq!(first_oracle.observation_index, 2);
    assert_eq!(first_oracle.latest_observation.block_timestamp, 1);

    let second =
        xone_protocol_math::exact_out::quote_exact_out(&first.next_pool, &output, false).unwrap();
    assert_eq!(second.amount_in, thin_out.consumed_in);
    let second_state = second.next_pool.v3.as_ref().unwrap();
    let fees = second_state.swap_fees.as_ref().unwrap();
    assert_eq!(fees.protocol_fees0, fee0);
    assert_eq!(fees.protocol_fees1, fee1);
    assert_eq!(fees.fee_growth_global0_x128, growth0);
    assert_eq!(fees.fee_growth_global1_x128, growth1);
    let second_oracle = second_state.oracle.as_ref().unwrap();
    assert_eq!(
        second_oracle.latest_observation,
        first_oracle.latest_observation
    );
    assert_eq!(
        second_oracle.ticks,
        before.v3.as_ref().unwrap().oracle.as_ref().unwrap().ticks
    );

    before.v3.as_mut().unwrap().fee_protocol = 999;
    assert_eq!(before.validate().unwrap_err().0, "V3_PROTOCOL_FEE_RANGE");
    let v3 = before.v3.as_mut().unwrap();
    v3.swap_fees = None;
    v3.oracle = None;
    before.validate().unwrap();
}

#[test]
fn pancake_v3_bsc_extra_state_requires_the_pinned_deployment() {
    let mut other_chain = pancake_bsc_with_swap_state();
    other_chain.chain_key = "evm:1".into();
    assert_eq!(other_chain.validate().unwrap_err().0, "V3_SWAP_FEE_SCOPE");

    let mut other_factory = pancake_bsc_with_swap_state();
    let v3 = other_factory.v3.as_mut().unwrap();
    v3.factory_code_sha256 = "11".repeat(32);
    v3.swap_fees = None;
    assert_eq!(other_factory.validate().unwrap_err().0, "V3_ORACLE_SCOPE");
}

#[test]
fn uniswap_v3_oracle_uses_initial_liquidity_and_updates_once_per_block() {
    let input: Amount = "20000000".parse().unwrap();
    let target: Amount = "18000000".parse().unwrap();
    let modulus = BigUint::one() << 160usize;
    for zero in [true, false] {
        let before = pool_with_oracle();
        let state = before.v3.as_ref().unwrap();
        let old = state.oracle.as_ref().unwrap();
        assert_eq!(
            V3State::from_proto(state.to_proto().unwrap()).unwrap(),
            *state
        );
        let growth = (BigUint::from(8u8) << 128usize) / &state.liquidity.0;
        let crossed = if zero { -120 } else { 120 };
        let index = old
            .ticks
            .iter()
            .position(|entry| entry.tick == crossed)
            .unwrap();
        let first = quote_exact_in(&before, &input, zero).unwrap();
        let next = first.next_pool.v3.as_ref().unwrap();
        let updated = next.oracle.as_ref().unwrap();
        assert_ne!(next.liquidity, state.liquidity);
        assert_eq!(updated.observation_index, 2);
        assert_eq!(updated.observation_cardinality, 4);
        assert_eq!(updated.latest_observation.block_timestamp, 1);
        assert_eq!(
            updated.latest_observation.tick_cumulative,
            old.latest_observation.tick_cumulative
        );
        assert_eq!(
            updated
                .latest_observation
                .seconds_per_liquidity_cumulative_x128,
            Amount((&modulus - 2u8 + &growth) % &modulus)
        );
        let crossed_tick = &updated.ticks[index];
        assert_eq!(crossed_tick.seconds_outside, 9);
        assert_eq!(
            crossed_tick.tick_cumulative_outside,
            ((1i64 << 55) - 17).to_string()
        );
        assert_eq!(
            crossed_tick.seconds_per_liquidity_outside_x128,
            Amount(growth + 3u8)
        );

        let second =
            xone_protocol_math::exact_out::quote_exact_out(&first.next_pool, &target, !zero)
                .unwrap();
        let restored = second
            .next_pool
            .v3
            .as_ref()
            .unwrap()
            .oracle
            .as_ref()
            .unwrap();
        assert_eq!(restored.observation_index, updated.observation_index);
        assert_eq!(restored.latest_observation, updated.latest_observation);
        assert_eq!(restored.ticks[index], old.ticks[index]);
    }
}

#[test]
fn uniswap_v3_oracle_leaves_ring_unchanged_when_the_tick_is_unchanged() {
    let before = pool_with_oracle();
    let swap = quote_exact_in(&before, &"100".parse().unwrap(), false).unwrap();
    let initial = before.v3.as_ref().unwrap();
    let after = swap.next_pool.v3.as_ref().unwrap();
    assert_ne!(after.sqrt_price_x96, initial.sqrt_price_x96);
    assert_eq!(after.tick, initial.tick);
    assert_eq!(after.oracle, initial.oracle);

    let mut wire = initial.to_proto().unwrap();
    wire.oracle.as_mut().unwrap().latest_observation = None;
    assert_eq!(
        V3State::from_proto(wire).unwrap_err().0,
        "V3_ORACLE_LATEST_REQUIRED"
    );
}

#[test]
fn uniswap_v3_oracle_clock_is_bound_to_the_canonical_snapshot() {
    let pool = pool_with_oracle();
    let pools = [pool];
    let oracle = pools[0].v3.as_ref().unwrap().oracle.as_ref().unwrap();
    let mut reference = SnapshotRef {
        block: BlockRef {
            chain_key: pools[0].chain_key.clone(),
            number_or_slot: 1,
            hash: "H1".into(),
            parent_hash: "H0".into(),
            timestamp_ms: oracle.bank_unix_timestamp * 1000,
        },
        schema_version: SCHEMA_VERSION,
        adapter_set_hash: "adapters".into(),
        canonical_epoch: 1,
        journal_seq: 1,
        online_generation: 1,
        scope_hash: scope_hash(&pools).unwrap(),
        writer_epoch: 1,
        owner_service: "parser".into(),
        owner_assignment_version: 1,
    };
    xone_domain::Snapshot::validate_scope(&reference, &pools, "parser", 1).unwrap();
    reference.block.timestamp_ms += 1;
    assert_eq!(
        xone_domain::Snapshot::validate_scope(&reference, &pools, "parser", 1)
            .unwrap_err()
            .0,
        "V3_ORACLE_SNAPSHOT_BANK"
    );
    let mut future = pools[0].v3.clone().unwrap();
    future.oracle.as_mut().unwrap().bank_unix_timestamp = 1;
    assert_eq!(future.validate().unwrap_err().0, "V3_ORACLE_TIMESTAMP");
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
            p.into_data().v3.unwrap().sqrt_price_x96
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
        assert_eq!(before.into_data().v3.unwrap(), initial);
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
    let after = exact_in.next_pool.into_data().v3.unwrap();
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
            let v = q.next_pool.into_data().v3.unwrap();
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
