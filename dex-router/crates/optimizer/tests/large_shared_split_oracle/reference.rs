//! All amounts and prices here are independent of the router's data types.
//! The specified token is always token0. ExactIn sells it, ExactOut buys it.
use num_bigint::BigUint;
use std::sync::OnceLock;

const Q96: u128 = 1 << 96;

fn ceil(n: BigUint, d: BigUint) -> BigUint {
    (n + &d - 1u8) / d
}

fn atoms(n: BigUint) -> u128 {
    n.try_into().unwrap()
}

// TickMath.getSqrtRatioAtTick. Derive the Q128 multipliers from 10000/10001
// by repeated squaring at Q256, retaining 128 guard bits before rounding.
pub(super) fn price(tick: i32) -> u128 {
    static FACTORS: OnceLock<Vec<BigUint>> = OnceLock::new();
    let factors = FACTORS.get_or_init(|| {
        let mut factor = ((BigUint::from(10_000u32) << 512usize) / 10_001u32).sqrt();
        (0..20)
            .map(|_| {
                let rounded = (&factor + (BigUint::from(1u8) << 127usize)) >> 128usize;
                factor = (&factor * &factor) >> 256usize;
                rounded
            })
            .collect()
    });
    let mut ratio = BigUint::from(1u8) << 128usize;
    for (bit, factor) in factors.iter().enumerate() {
        if tick.unsigned_abs() & (1 << bit) != 0 {
            ratio = (ratio * factor) >> 128usize;
        }
    }
    if tick > 0 {
        ratio = ((BigUint::from(1u8) << 256usize) - 1u8) / ratio;
    }
    atoms(ceil(ratio, BigUint::from(1u64 << 32)))
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Route {
    pub(super) start: u128,
    pub(super) tick: u128,
    pub(super) end: u128,
    pub(super) wide: u128,
    pub(super) narrow: u128,
}

impl Route {
    /// Independent quote plus the final one-range state. The state is kept in
    /// the oracle so a replay can check the tick crossing and liquidity-net
    /// transition without asking the production router to reprice the leg.
    pub(super) fn quote_state(self, out: bool, q: u128) -> (u128, bool, u128, i32, u128) {
        if q == 0 {
            return (0, false, self.start, 0, self.wide + self.narrow);
        }
        {
            let Self {
                start,
                tick,
                end,
                wide,
                narrow,
            } = self;
            let mut remaining = q;
            let mut value = 0;
            let mut crossed_tick = false;
            for (a, b, l) in [(start, tick, wide + narrow), (tick, end, wide)] {
                let liquidity = BigUint::from(l) * Q96;
                let delta = &liquidity * a.abs_diff(b);
                let product = BigUint::from(a) * b;
                let capacity = if out {
                    atoms(delta / product)
                } else {
                    (atoms(ceil(delta, product)) * 1000).div_ceil(997)
                };
                let next = if remaining >= capacity {
                    b
                } else {
                    let net = if out {
                        remaining
                    } else {
                        remaining * 997 / 1000
                    };
                    let change = BigUint::from(a) * net;
                    let d = if out {
                        &liquidity - change
                    } else {
                        &liquidity + change
                    };
                    atoms(ceil(liquidity * a, d))
                };
                let dy = BigUint::from(l) * a.abs_diff(next);
                value += if out {
                    (atoms(ceil(dy, Q96.into())) * 1000).div_ceil(997)
                } else {
                    atoms(dy / Q96)
                };
                if remaining <= capacity {
                    let crossed = crossed_tick || (b == tick && remaining >= capacity) || a == tick;
                    return (
                        value,
                        crossed,
                        next,
                        if crossed {
                            if out {
                                60
                            } else {
                                -60
                            }
                        } else {
                            0
                        },
                        if crossed { wide } else { wide + narrow },
                    );
                }
                if b == tick {
                    crossed_tick = true;
                }
                remaining -= capacity;
            }
            panic!("trade exhausted the wide position")
        }
    }
}
