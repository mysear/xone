//! Full Infinity Bin ledger differential, through both the manager and the router.
//! Every test (also when selected by name) first checks the independent oracle.
#[path = "infinity_bin_online_random_differential/fixtures.rs"]
mod fixtures;
#[path = "infinity_bin_online_random_differential/model.rs"]
mod model;
#[path = "infinity_bin_online_random_differential/random.rs"]
mod random;
#[path = "infinity_bin_online_random_differential/reject.rs"]
mod reject;

use num_bigint::BigUint;
use std::sync::Once;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{infinity_bin_online, work_budget, Swap};

fn calibrated() {
    static FIXTURES: Once = Once::new();
    FIXTURES.call_once(fixtures::calibrate);
}

#[test]
fn original_contracts_calibrate_the_oracle() {
    calibrated();
}

fn check(
    pool: &Pool,
    amount: &BigUint,
    left: bool,
    exact_out: bool,
) -> Result<model::Outcome, &'static str> {
    pool.validate().expect("invalid generated pool");
    let expected = model::quote(pool, amount, left, exact_out);
    compare(pool, amount, left, exact_out, &expected);
    expected
}

// Deliberate admission faults and external traversal caps have explicit oracles.
fn invalid(pool: &Pool, amount: &BigUint, left: bool, exact_out: bool, code: &'static str) {
    compare(pool, amount, left, exact_out, &Err(code));
}

fn compare(
    pool: &Pool,
    amount: &BigUint,
    left: bool,
    exact_out: bool,
    expected: &Result<model::Outcome, &'static str>,
) {
    let amount = Amount(amount.clone());
    let fields = |s: Swap| {
        (
            s.consumed_in,
            s.amount_out,
            Some(s.remaining_in),
            s.next_pool,
        )
    };
    for router in [false, true] {
        let mut visits = 0;
        let actual = work_budget::count_visits(
            || match (router, exact_out) {
                (false, false) => {
                    infinity_bin_online::quote_exact_in(pool, &amount, left).map(fields)
                }
                (false, true) => {
                    infinity_bin_online::quote_exact_out(pool, &amount, left).map(fields)
                }
                (true, false) => {
                    xone_protocol_math::quote_exact_in(pool, &amount, left).map(fields)
                }
                (true, true) => xone_protocol_math::quote_exact_out(pool, &amount, left)
                    .map(|s| (s.amount_in, s.amount_out, None, s.next_pool)),
            },
            |n| visits = n,
        );
        let case = format!(
            "router={router} exact_out={exact_out} left={left} amount={amount} pool={}",
            pool.pool_id
        );
        match (expected, actual) {
            (Ok(q), Ok((input, output, remaining, pool))) => {
                let s = &q.swap;
                assert_eq!(s.consumed_in, input, "{case} consumed_in");
                assert_eq!(s.amount_out, output, "{case} amount_out");
                if let Some(value) = remaining {
                    assert_eq!(s.remaining_in, value, "{case} remaining_in");
                }
                if s.next_pool != pool {
                    pool_mismatch(&case, &s.next_pool, &pool);
                }
                assert_eq!(u64::from(q.steps), visits, "{case} visits");
            }
            (Err(want), Err(got)) => assert_eq!(*want, got.0, "{case} error"),
            (Ok(q), Err(got)) => panic!(
                "{case} expected in={} out={}, got {got}",
                q.swap.consumed_in, q.swap.amount_out
            ),
            (Err(want), Ok((input, output, ..))) => {
                panic!("{case} expected {want}, got in={input} out={output}")
            }
        }
    }
}

// Keep diagnostics small even for forty bins. Equality above compares the
// actual PoolData, including identity, snapshot fields and all tree words.
#[cold]
fn pool_mismatch(case: &str, expected: &Pool, actual: &Pool) -> ! {
    let a = serde_json::to_string_pretty(expected).unwrap();
    let b = serde_json::to_string_pretty(actual).unwrap();
    for (index, (want, got)) in a.lines().zip(b.lines()).enumerate() {
        if want != got {
            panic!(
                "{case} next_pool line {} expected {want}, got {got}",
                index + 1
            );
        }
    }
    panic!("{case} next_pool mismatch: {expected:?} vs {actual:?}")
}
