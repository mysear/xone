//! Single-fault rejection matrix for the two LM quote adapters.
//!
//! Unreachable guards in the settlement code, for a validated parent:
//! * REWARD_END_WIDTH follows a mask to 32 bits. CORE_REQUIRED and
//!   BSC4_ARITHMETIC_LEDGER unwrap slots always written by successful swaps.
//!   Exact output returns the requested target after exhausting its remainder,
//!   so EXACT_OUT_TARGET_NOT_CONSERVED cannot fire.
//! * Bitmap/core/ledger/LM tick bijections rule out CORE_TICK_REQUIRED and
//!   TICK_REQUIRED. Both validators walk the entire liquidity window in both
//!   directions, ruling out LIQUIDITY_UNDERFLOW and LIQUIDITY_OVERFLOW.
//! * At every price 2^-64 < sqrt(P) < 2^64, each rounded input delta is
//!   <= L * 2^64 + 1. Even a partial step costs at most the full step, with
//!   fee multiplier <= 10^6. For L > 0, fee/L < 2^85. Thus fee * 10000 fits
//!   256 bits (L < 2^128), and fee * 2^128 / L fits too. Zero liquidity
//!   crosses for free. This excludes PROTOCOL_MULTIPLICATION_OVERFLOW and
//!   FEE_GROWTH_WIDTH. Even 8192 such steps cannot overflow int256.
//! * The V3 partial-price branch requires a positive capacity strictly larger
//!   than the remainder. Price and denominator stay positive and bounded by
//!   the step endpoints. Zero liquidity, output-price overflow/underflow,
//!   division-by-zero and price-range guards cannot fire there. Rounding
//!   input down before the step and fees up at its target conserves input.
//!   Embedded V3 fee/oracle ledgers are rejected before trace execution.
//! * V3_FACTORY_IDENTITY is shadowed by parent address and factory digest
//!   validation (bypassing both in BSC would require two faults). BSC local
//!   tick key edits hit MIGRATION_TICK_BINDING before LM TICK_ORDER.
use super::*;
use std::collections::BTreeMap;
use xone_domain::{
    v3::{V3SwapFeeState, V3TickFeeGrowth},
    v3_oracle::{V3OracleObservation, V3OracleState, V3TickOracle},
};

type Counts = BTreeMap<&'static str, usize>;

fn rejected<T>(code: &'static str, production: Result<T>, counts: &mut Counts) {
    // For a malformed parent the explicit violated invariant supplies the
    // reference, independently of validate(). Valid parents also run compare().
    match (Err::<(), _>(err(code)), production) {
        (Err(want), Err(got)) => assert_eq!(want, got, "expected {code}"),
        _ => panic!("unexpected success for {code}"),
    }
    *counts.entry(code).or_default() += 1;
}

fn malformed(pool: &Pool, zero: bool, out: bool, counts: &mut Counts) {
    pool.validate().unwrap();
    let one = Amount(N::one());
    let bsc = pool.pancake_bsc_lm.is_some();
    // Quote-level guards are exercised from an otherwise valid parent. These
    // are independent requests, so the state itself is never reused after a
    // successful settlement.
    rejected(
        if out {
            "EXACT_OUT_ZERO_OUTPUT"
        } else {
            "ZERO_INPUT"
        },
        compare(pool, &Amount::zero(), zero, out),
        counts,
    );
    rejected(
        if out {
            "V3_OUTPUT_INT256_RANGE"
        } else {
            "V3_INPUT_INT256_RANGE"
        },
        compare(pool, &Amount(N::one() << 255usize), zero, out),
        counts,
    );
    let mut step_limited = pool.clone();
    ledger_mut(&mut step_limited).core.max_steps = 1;
    let wide = Amount(maximum(pool, zero, out));
    rejected(
        "V3_MAX_STEPS",
        compare(&step_limited, &wide, zero, out),
        counts,
    );
    let beyond = Amount(wide.0.clone() + N::one());
    rejected(
        "V3_TICK_RANGE_INCOMPLETE",
        compare(pool, &beyond, zero, out),
        counts,
    );
    let mut bad = |code, edit: fn(&mut Pool)| {
        let mut broken = pool.clone();
        edit(&mut broken);
        assert_ne!(pool, &broken, "{code}");
        // Dispatch by the original profile even when the fault removes it.
        let result = if bsc {
            if out {
                pancake_bsc_lm::quote_exact_out(&broken, &one, zero)
            } else {
                pancake_bsc_lm::quote_exact_in(&broken, &one, zero)
            }
        } else {
            if out {
                pancake_lm::quote_exact_out(&broken, &one, zero)
            } else {
                pancake_lm::quote_exact_in(&broken, &one, zero)
            }
        };
        rejected(code, result, counts);
    };
    bad("POOL_MODEL_AMBIGUOUS", |p| {
        p.v3 = Some(ledger(p).core.clone())
    });
    // The LM profile validator runs before the generic pool identity checks.
    bad("PANCAKE_LM_PROFILE", |p| p.fee_denominator = 0);
    bad("PANCAKE_LM_TOKEN_ORDER", |p| p.token0 = p.token1.clone());
    bad("PANCAKE_LM_IDENTITY_ALIAS", |p| {
        p.pool_id = p.token1.clone()
    });
    bad("PANCAKE_LM_PARENT_BINDING", |p| {
        ledger_mut(p).master_chef.pool_address = p.token0.clone();
    });
    if bsc {
        bad("BSC4_STATE_REQUIRED", |p| p.pancake_bsc_lm = None);
        bad("BSC4_PARENT_BINDING", |p| p.adapter_version.clear());
        bad("BSC4_CODE_TEMPLATE", |p| {
            ledger_mut(p).lm.template_sha256.clear()
        });
        bad("BSC4_PREDECESSOR_TOKEN_ALIAS", |p| {
            p.pancake_bsc_lm.as_mut().unwrap().predecessors[0].address = p.token1.clone();
        });
        bad("BSC4_PREDECESSOR_IDENTITY", |p| {
            p.pancake_bsc_lm.as_mut().unwrap().predecessors[1]
                .code_sha256
                .clear();
        });
        bad("BSC4_MIGRATION_SCOPE", |p| {
            p.pancake_bsc_lm.as_mut().unwrap().flags.pop();
        });
        bad("BSC4_MIGRATION_TICK_BINDING", |p| {
            p.pancake_bsc_lm.as_mut().unwrap().flags[0].tick += 1;
        });
        bad("BSC4_PREDECESSOR_TICK_SCOPE", |p| {
            p.pancake_bsc_lm.as_mut().unwrap().predecessors[2].flags[0].tick += 1;
        });
        // BSC's own wrapper checks PARENT_BINDING before Pool::validate.
        // The legacy ExactOut wrapper validates the supplied parent first.
        let mut wrong = pool.clone();
        wrong.protocol.clear();
        rejected(
            "BSC4_PROTOCOL_MISMATCH",
            pancake_lm::quote_exact_out(&wrong, &one, zero),
            counts,
        );
    } else {
        bad("PANCAKE_LM_CONTEXT_REQUIRED", |p| p.pancake_lm = None);
        bad("PANCAKE_LM_PROTOCOL_MISMATCH", |p| p.protocol.clear());
        bad("PANCAKE_LM_TICK_ORDER", |p| {
            let ticks = &mut ledger_mut(p).lm.ticks;
            ticks[1].tick = ticks[0].tick;
        });
        let mut other = ledger(pool).clone();
        other.block_number ^= 1;
        rejected(
            "PANCAKE_LM_STATE_PARENT_MISMATCH",
            pancake_lm::quote_state(pool, &other, &one, zero),
            counts,
        );
    }
    // Set the receiving vault to its reserved fee counter. This preserves the
    // pre-swap invariant and uses a target just above the counter for exact-out
    // (or the generator's positive exact-in output), so the first transfer
    // deterministically reaches RAW_BALANCE.
    let mut raw_broken = pool.clone();
    if zero {
        ledger_mut(&mut raw_broken).protocol_fees1 = Amount::zero();
        ledger_mut(&mut raw_broken).raw_balance1 = Amount(N::one());
    } else {
        ledger_mut(&mut raw_broken).protocol_fees0 = Amount::zero();
        ledger_mut(&mut raw_broken).raw_balance0 = Amount(N::one());
    }
    let raw_floor = if out { N::one() } else { N::from(1_000u32) };
    let raw_limit = maximum(pool, zero, out);
    let raw_amount = Amount(if raw_limit > raw_floor {
        raw_limit - N::one()
    } else {
        raw_floor
    });
    rejected(
        "PANCAKE_LM_RAW_BALANCE",
        actual(&raw_broken, &raw_amount, zero, out),
        counts,
    );

    let mut bad = |code, edit: fn(&mut PancakeLmState)| {
        let mut broken = pool.clone();
        edit(ledger_mut(&mut broken));
        assert_ne!(pool, &broken, "{code}");
        let result = if bsc {
            if out {
                pancake_bsc_lm::quote_exact_out(&broken, &one, zero)
            } else {
                pancake_bsc_lm::quote_exact_in(&broken, &one, zero)
            }
        } else {
            if out {
                pancake_lm::quote_exact_out(&broken, &one, zero)
            } else {
                pancake_lm::quote_exact_in(&broken, &one, zero)
            }
        };
        rejected(code, result, counts);
    };
    bad("POOL_ADDRESS_NOT_CANONICAL", |s| s.master_chef.cake.clear());
    bad("PANCAKE_LM_ZERO_ADDRESS", |s| {
        s.master_chef.weth = format!("0x{:040}", 0)
    });
    bad("PANCAKE_LM_MASTER_CHEF_IDENTITY", |s| {
        s.master_chef.pool_pid = Amount::zero()
    });
    bad("PANCAKE_LM_REWARD_VIEW_MISMATCH", |s| {
        s.master_chef.view_end_time.0 += 1u8
    });
    bad("PANCAKE_LM_IMPLEMENTATION", |s| s.lm.code_sha256.clear());
    bad("PANCAKE_LM_CORE_OBSERVATION_BINDING", |s| {
        s.fee_protocol ^= 1
    });
    bad("PANCAKE_LM_CODE_OR_LOCK", |s| s.unlocked = false);
    bad("PANCAKE_LM_CODE_DIGEST", |s| s.token1_code_sha256.clear());
    bad("PANCAKE_LM_BANK", |s| s.timestamp = u64::MAX);
    // Keep the pre-swap invariant valid (fees equal the receiving balance),
    // then any positive transfer makes the reserved counter unrepresentable.
    if zero {
        bad("PANCAKE_LM_PROTOCOL_RAW_BALANCE", protocol_raw_balance1);
    } else {
        bad("PANCAKE_LM_PROTOCOL_RAW_BALANCE", protocol_raw_balance0);
    }
    bad("PANCAKE_LM_AMOUNT_WIDTH", |s| {
        s.protocol_fees0 = Amount(N::one() << 128usize)
    });
    bad("PANCAKE_LM_MAX_LIQUIDITY", |s| {
        s.max_liquidity_per_tick = Amount::zero()
    });
    bad("PANCAKE_LM_COMPLETE_TICK_SCOPE", |s| {
        s.ticks.pop();
    });
    bad("PANCAKE_LM_CORE_TICK_VALUES", |s| {
        s.ticks[0].initialized = false
    });
    bad("PANCAKE_LM_TICK_CORRESPONDENCE", |s| s.ticks[0].tick += 1);
    bad("PANCAKE_LM_SIGNED56", |s| {
        s.ticks[0].tick_cumulative_outside = (1i64 << 55).to_string()
    });
    bad("PANCAKE_LM_OBSERVATION_SCOPE", |s| s.max_observations = 0);

    bad("POOL_FACTORY_IDENTITY", |s| {
        s.core.implementation = "invalid".into()
    });
    bad("POOL_CODE_IDENTITY", |s| {
        s.core.factory_code_sha256 = "invalid".into()
    });
    bad("V3_IMPLEMENTATION_IDENTITY", |s| {
        s.core.implementation_code_sha256 = "a".repeat(64)
    });
    bad("V3_STATE_LIMIT", |s| s.core.max_steps = 0);
    bad("V3_CODE_IDENTITY", |s| s.core.code_sha256.clear());
    bad("V3_PRICE_WIDTH", |s| s.core.sqrt_price_x96 = Amount::zero());
    bad("V3_PRICE_TICK_MISMATCH", |s| {
        s.core.sqrt_price_x96 = Amount(N::one())
    });
    bad("V3_LIQUIDITY_WIDTH", |s| {
        s.core.liquidity = Amount(N::one() << 128usize)
    });
    bad("V3_BITMAP_SEQUENCE", |s| {
        s.core.tick_words[0].word_pos = 32768
    });
    bad("V3_INCOMPLETE_TICKS", |s| {
        s.core.ticks.pop();
    });
    bad("V3_TICK_GROSS", |s| {
        s.core.ticks[0].liquidity_gross = Amount::zero()
    });
    bad("V3_LIQUIDITY_NET_WIDTH", |s| {
        s.core.ticks[0].liquidity_net = "00".into()
    });
    bad("V3_TICK_NET", |s| {
        s.core.ticks[0].liquidity_net = i128::MAX.to_string()
    });
    // The generator's curve closes to zero on either side of the current tick.
    bad("V3_WINDOW_LIQUIDITY", |s| s.core.liquidity = Amount::zero());

    bad("V3_SWAP_FEE_SCOPE", |s| s.core.swap_fees = Some(fees(s)));
    bad("V3_SWAP_FEE_STATE", |s| {
        let mut f = fees(s);
        f.ticks.pop();
        s.core.swap_fees = Some(f);
    });
    bad("V3_ORACLE_SCOPE", |s| s.core.oracle = Some(oracle(s)));
    bad("V3_ORACLE_CARDINALITY", |s| {
        s.core.oracle = Some(V3OracleState {
            observation_cardinality: 0,
            ..oracle(s)
        });
    });
    bad("V3_ORACLE_TIMESTAMP", |s| {
        s.core.oracle = Some(V3OracleState {
            bank_unix_timestamp: 0,
            ..oracle(s)
        });
    });
    bad("V3_ORACLE_TICKS", |s| {
        s.core.oracle = Some(V3OracleState {
            ticks: vec![],
            ..oracle(s)
        });
    });
    bad("V3_ORACLE_SECONDS_PER_LIQUIDITY", |s| {
        let mut o = oracle(s);
        o.ticks[0].seconds_per_liquidity_outside_x128 = Amount(N::one() << 160usize);
        s.core.oracle = Some(o);
    });
    bad("V3_ORACLE_TICK_CUMULATIVE", |s| {
        let mut o = oracle(s);
        o.ticks[0].tick_cumulative_outside = (1i64 << 55).to_string();
        s.core.oracle = Some(o);
    });
}

fn protocol_raw_balance0(s: &mut PancakeLmState) {
    s.raw_balance0 = Amount(N::one());
    s.protocol_fees0 = Amount(N::from(2u8));
}
fn protocol_raw_balance1(s: &mut PancakeLmState) {
    s.raw_balance1 = Amount(N::one());
    s.protocol_fees1 = Amount(N::from(2u8));
}

pub(super) fn run() {
    // Every code in the matrix is exercised from ten independently generated
    // valid states for each profile. A fixed stream keeps failures reproducible
    // without coupling direction or exact-in/exact-out to a loop index.
    super::fixtures();
    let mut rng = Rng(0x7e57_1ec7_8bad_f00d);
    let mut counts = Counts::new();
    for _ in 0..10 {
        let p = generate(&mut rng, false);
        malformed(&p, rng.bit(), rng.bit(), &mut counts);
    }
    for _ in 0..10 {
        let p = generate(&mut rng, true);
        malformed(&p, rng.bit(), rng.bit(), &mut counts);
    }
    for (code, n) in counts {
        assert!(n >= 10, "{code} only had {n} random states");
    }
}

#[test]
fn random_single_fault_rejections_have_exact_codes() {
    run();
}

fn fees(s: &PancakeLmState) -> V3SwapFeeState {
    V3SwapFeeState {
        fee_growth_global0_x128: s.fee_growth_global0.clone(),
        fee_growth_global1_x128: s.fee_growth_global1.clone(),
        protocol_fees0: s.protocol_fees0.clone(),
        protocol_fees1: s.protocol_fees1.clone(),
        ticks: s
            .ticks
            .iter()
            .map(|t| V3TickFeeGrowth {
                tick: t.tick,
                fee_growth_outside0_x128: t.fee_growth_outside0.clone(),
                fee_growth_outside1_x128: t.fee_growth_outside1.clone(),
            })
            .collect(),
    }
}

fn oracle(s: &PancakeLmState) -> V3OracleState {
    V3OracleState {
        bank_unix_timestamp: 1,
        observation_index: 0,
        observation_cardinality: 1,
        observation_cardinality_next: 1,
        latest_observation: V3OracleObservation {
            block_timestamp: 1,
            tick_cumulative: "0".into(),
            seconds_per_liquidity_cumulative_x128: Amount::zero(),
        },
        ticks: s
            .ticks
            .iter()
            .map(|t| V3TickOracle {
                tick: t.tick,
                tick_cumulative_outside: t.tick_cumulative_outside.clone(),
                seconds_per_liquidity_outside_x128: t.seconds_per_liquidity_outside_x128.clone(),
                seconds_outside: t.seconds_outside,
            })
            .collect(),
    }
}
