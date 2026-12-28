//! Pool.sol (Velodrome b3065d8b, Aerodrome 1ba30815).
//! The swap settles on k >= k_before, after transferring the floored fee.
use super::{Rng, N};
use num_traits::{One, Zero};
use serde_json::json;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{quote_exact_in, quote_exact_out};

const UNIT: u64 = 1_000_000_000_000_000_000;

// The three intermediate floors in _f precede the final product.
fn k(x: &N, y: &N) -> N {
    (x * y / UNIT) * (x * x / UNIT + y * y / UNIT) / UNIT
}

// Solve the cubic with Newton's method. The generated normalized reserves
// exceed one whole token. Hence k is strictly increasing in y, so checking
// both sides of the final atom also proves the contract's _get_y rounding.
// In this range the two pools' different tests for a zero upward step
// (_f vs re-scaling through _k) need no approximation to the accepted root.
fn root(x: &N, target: &N, mut y: N) -> N {
    assert!(x > &N::from(UNIT));
    let cube = x * x / UNIT * x / UNIT;
    for _ in 0..255 {
        let value = k(x, &y);
        let slope = &cube + (y.pow(2) / UNIT) * x * 3u8 / UNIT;
        if value < *target {
            y += ((target - value) * UNIT / slope).max(N::one());
        } else {
            let step = (value - target) * UNIT / slope;
            if step.is_zero() && k(x, &(&y - 1u8)) < *target {
                return y;
            }
            y -= step.max(N::one());
        }
    }
    panic!("Solidly cubic failed to converge")
}

// Keep the independent arithmetic in trade order. Only the adapter below
// maps the amounts back to token0 and token1.
struct Pair {
    x: N,
    y: N,
    sx: u64,
    sy: u64,
    fee: u64,
    zero: bool,
}

#[derive(Default)]
struct SplitStats {
    checked: usize,
    gains: usize,
    max_ratio_scaled: N,
}

impl Pair {
    fn pool(&self, velo: bool) -> Pool {
        let (protocol, chain, version) = if velo {
            ("velodrome-v2-stable", "evm:10", "b3065d8b-1")
        } else {
            ("aerodrome-v2-stable", "evm:8453", "pool-1")
        };
        let (a, b, sa, sb) = if self.zero {
            (&self.x, &self.y, self.sx, self.sy)
        } else {
            (&self.y, &self.x, self.sy, self.sx)
        };
        serde_json::from_value(json!({
            "chain_key": chain, "protocol": protocol, "adapter_version": format!("{protocol}/{version}"),
            "pool_id": format!("0x{:040x}", 3), "token_behavior": "standard",
            "token0": format!("0x{:040x}", 1), "token1": format!("0x{:040x}", 2),
            "reserve0": a.to_string(), "reserve1": b.to_string(),
            "fee_numerator": self.fee, "fee_denominator": 10000,
            "stable": {
                "code_sha256": "a".repeat(64), "factory": format!("0x{:040x}", 4),
                "factory_code_sha256": "b".repeat(64), "amplification": "0",
                "rate0": (UNIT / sa).to_string(), "rate1": (UNIT / sb).to_string(),
                "max_iterations": 255, "admin_fee": 0
            }
        })).unwrap()
    }

    fn fee_paid(&self, input: &N) -> N {
        input * self.fee / 10_000u64
    }

    fn output(&self, input: &N) -> N {
        let x = &self.x * self.sx;
        let y = &self.y * self.sy;
        let invariant = k(&x, &y);
        let new_x = x + (input - self.fee_paid(input)) * self.sx;
        (&y - root(&new_x, &invariant, y.clone())) / self.sy
    }

    fn input(&self, target: &N) -> N {
        // Solve for the *input reserve* using symmetry of k; then round
        // up to a whole raw token atom. Net = ceil(gross * (1-fee)).
        let x = &self.x * self.sx;
        let y = &self.y * self.sy;
        let invariant = k(&x, &y);
        let next_y = y - target * self.sy;
        let required = root(&next_y, &invariant, &x * 4u8);
        let net = (required - x + self.sx - 1u8) / self.sx;
        (net - 1u8) * 10_000u64 / (10_000 - self.fee) + 1u8
    }

    fn settle(&self, pool: &Pool, dx: &N, dy: &N) -> Self {
        // The adapter exposes no fee field.  The independent floor formula
        // below is therefore checked through both raw post-reserves.
        let fee = self.fee_paid(dx);
        let next_x = &self.x + dx - fee;
        let next_y = &self.y - dy;
        if self.zero {
            assert_eq!(pool.reserve0.0, next_x, "input reserve poststate");
            assert_eq!(pool.reserve1.0, next_y, "output reserve poststate");
        } else {
            assert_eq!(pool.reserve1.0, next_x, "input reserve poststate");
            assert_eq!(pool.reserve0.0, next_y, "output reserve poststate");
        }
        Self {
            x: next_x,
            y: next_y,
            ..*self
        }
    }

    fn check_in(&self, pool: &Pool, input: &N) -> Option<(N, Pool, Self)> {
        let quote = quote_exact_in(pool, &Amount(input.clone()), self.zero);
        let expected = self.output(input);
        if expected.is_zero() {
            let code = if input.is_zero() {
                "AERO_INPUT_PARAMETERS"
            } else {
                "INSUFFICIENT_OUTPUT"
            };
            assert_eq!(quote.unwrap_err().0, code);
            return None;
        }
        let actual = quote.unwrap();
        assert_eq!(actual.consumed_in.0, *input);
        assert_eq!(actual.amount_out.0, expected);
        let next = self.settle(&actual.next_pool, input, &expected);
        Some((expected, actual.next_pool, next))
    }

    fn split(&self, pool: &Pool, input: &N, once: &N, stats: &mut SplitStats) -> bool {
        if input <= &N::one() {
            return false;
        }
        let left = input / 2u8;
        let right = input - &left;
        let a = self.output(&left);
        let first_model = Self {
            x: &self.x + &left - self.fee_paid(&left),
            y: &self.y - &a,
            ..*self
        };
        let Some((actual_a, state, _)) = self.check_in(pool, &left) else {
            return false;
        };
        assert_eq!(actual_a, a);
        let b = first_model.output(&right);
        let Some((actual_b, _, _)) = first_model.check_in(&state, &right) else {
            return false;
        };
        assert_eq!(actual_b, b);
        stats.checked += 1;
        let total = &a + &b;
        if total > *once {
            let gain = &total - once;
            stats.gains += 1;
            let ratio = &gain * N::from(UNIT) / once;
            stats.max_ratio_scaled = stats.max_ratio_scaled.clone().max(ratio);
            let bound = once * self.fee / (10_000u64 - self.fee) + 2u8;
            // The first leg leaves its floored LP fee in the pool. That
            // retained liquidity bounds the split gain, while two final raw
            // floors contribute at most two atoms.
            assert!(
                gain <= bound,
                "split gain {gain} exceeds retained-fee bound {bound}"
            );
        }
        true
    }
}

fn trade(rng: &mut Rng, case: usize, reserve: &N) -> N {
    match (case + rng.next() as usize) % 16 {
        0 => N::one(),
        1..=3 => N::from(2u64 + rng.next() % 3),
        4..=9 => (reserve / N::from(10u64).pow(1 + (rng.next() % 6) as u32)).max(N::one()),
        10 => reserve * 3u8 / 10u8,
        _ => (reserve * (1 + rng.next() % 300_000) / 1_000_000u64).max(N::one()),
    }
}

fn run(velo: bool, mut rng: Rng) {
    let scales = [1_000_000_000_000u64, 10_000_000_000, 1];
    let (mut accepted, mut rejected, mut inverses) = (0, 0, 0);
    let mut split_stats = SplitStats::default();
    for case in 0..400 {
        let sx = scales[case % 3];
        let sy = scales[case / 3 % 3];
        let small = 1_000 + rng.next() % 90_000;
        let large = small
            * match case % 11 {
                0 => 1,
                1 => 100,
                _ => 1 + rng.next() % 100,
            };
        let (x, y) = if rng.next() & 1 == 0 {
            (small, large)
        } else {
            (large, small)
        };
        let pair = Pair {
            x: N::from(x) * (UNIT / sx),
            y: N::from(y) * (UNIT / sy),
            sx,
            sy,
            fee: rng.next() % 301,
            zero: rng.next() & 1 == 0,
        };
        let pool = pair.pool(velo);
        let dx = trade(&mut rng, case, &pair.x);
        if let Some((once, _, _)) = pair.check_in(&pool, &dx) {
            accepted += 1;
            pair.split(&pool, &dx, &once, &mut split_stats);
        } else {
            rejected += 1;
        }
        let target = trade(&mut rng, case + 3, &pair.y);
        let required = pair.input(&target);
        let quote = quote_exact_out(&pool, &Amount(target.clone()), pair.zero).unwrap();
        assert_eq!(quote.amount_in.0, required);
        assert_eq!(quote.amount_out.0, target);
        pair.settle(&quote.next_pool, &required, &target);
        let (out, _, _) = pair.check_in(&pool, &required).unwrap();
        assert!(out >= target);
        if let Some((previous, _, _)) = pair.check_in(&pool, &(&required - 1u8)) {
            assert!(previous < target);
        }
        // A rejected one-atom trial is already checked by check_in against the
        // protocol's explicit insufficient-output error path.
        inverses += 1;
    }
    eprintln!(
        "Solidly velo={velo} ExactIn={accepted} rejected={rejected} ExactOut={inverses} split_checked={} gains={} max_gain_ratio_scaled={}",
        split_stats.checked, split_stats.gains, split_stats.max_ratio_scaled
    );
    assert_eq!(accepted + rejected, 400);
    assert!(accepted >= 200 && inverses >= 200 && split_stats.checked >= 200);
}

#[test]
fn aerodrome_stable() {
    run(false, Rng(0xae00_10b0_e000_0002));
}

#[test]
fn velodrome_stable() {
    run(true, Rng(0xbe10_d00e_0000_0002));
}
