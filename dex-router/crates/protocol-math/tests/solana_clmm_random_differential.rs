//! Solana CLMM extensions. The static differential covers ordinary curve swaps.
//! Keep this oracle independent of production tick, fee and quote functions.
//! Reference harnesses under integration/tools/reference use Raydium 6d7a0f82
//! and Whirlpool cc683ec9. The fixture tests pin both integer conventions.
#[path = "solana_clmm_random_differential/curve.rs"]
mod curve;
#[path = "solana_clmm_random_differential/orca.rs"]
mod orca;
#[path = "solana_clmm_random_differential/position.rs"]
mod position;
#[path = "solana_clmm_random_differential/ray.rs"]
mod ray;
#[path = "solana_clmm_random_differential/ray_fixtures.rs"]
mod ray_fixtures;

use curve::{ceil, deltas, fee, gross, price, step, tick_at, Step};
use num_bigint::BigUint;
use serde_json::Value;
use xone_domain::{Amount, Result};
use xone_protocol_math::Swap;

fn amount(n: impl Into<BigUint>) -> Amount {
    Amount(n.into())
}

// SplitMix64. Each test owns its stream, including the separate draws for
// direction, amount specification and amount. Coverage never drives sampling.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }

    fn bit(&mut self) -> bool {
        self.next() >> 63 != 0
    }

    fn range(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo <= hi);
        let len = u128::from(hi - lo) + 1;
        lo + ((u128::from(self.next()) * len) >> 64) as u64
    }

    // Uniform over binary orders of magnitude. Include exact endpoints and
    // keep the first/last (possibly truncated) buckets within the interval.
    fn log(&mut self, lo: u64, hi: u64) -> u64 {
        assert!(lo <= hi);
        match self.next() % 16 {
            0 => lo,
            1 => hi,
            _ if lo == hi => lo,
            _ => {
                let b = self.range(lo.max(1).ilog2().into(), hi.ilog2().into());
                let l = 1u64 << b;
                self.range(lo.max(l), hi.min(l | (l - 1)))
            }
        }
    }

    fn wide(&mut self) -> u128 {
        match self.next() % 16 {
            0 => 0,
            1 => u128::MAX,
            2 => 1,
            _ => {
                let top = 1u128 << self.range(0, 127);
                let bits = (u128::from(self.next()) << 64) | u128::from(self.next());
                top | (bits & (top - 1))
            }
        }
    }
}

// Use structural equality on the hot path. On failure show the first field
// that differs, even deep in a tick array or a packed Token-2022 account.
fn mismatch(path: &str, a: &Value, b: &Value) -> ! {
    match (a, b) {
        (Value::Object(x), Value::Object(y)) => {
            for key in x.keys().chain(y.keys()) {
                if x.get(key) != y.get(key) {
                    mismatch(&format!("{path}.{key}"), &a[key], &b[key]);
                }
            }
        }
        (Value::Array(x), Value::Array(y)) => {
            assert_eq!(x.len(), y.len(), "{path}.len");
            for (i, (l, r)) in x.iter().zip(y).enumerate() {
                if l != r {
                    mismatch(&format!("{path}[{i}]"), l, r);
                }
            }
        }
        _ => {}
    }
    panic!("{path}: reference={a} actual={b}")
}

#[track_caller]
fn check_swap(expected: Result<Swap>, actual: Result<Swap>) -> Result<Swap> {
    match (expected, actual) {
        (Ok(a), Ok(b)) => {
            assert_eq!(a.consumed_in, b.consumed_in, "consumed_in");
            assert_eq!(a.amount_out, b.amount_out, "amount_out");
            assert_eq!(a.remaining_in, b.remaining_in, "remaining_in");
            if a.next_pool != b.next_pool {
                mismatch(
                    "next_pool",
                    &serde_json::to_value(&a.next_pool).unwrap(),
                    &serde_json::to_value(&b.next_pool).unwrap(),
                );
            }
            Ok(b)
        }
        (Err(a), Err(b)) => {
            assert_eq!(a, b, "rejection");
            Err(b)
        }
        (Err(e), Ok(_)) => panic!("reference rejected {e}, actual succeeded"),
        (Ok(_), Err(e)) => panic!("reference succeeded, actual rejected {e}"),
    }
}
