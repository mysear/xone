//! All amounts and prices here are independent of the router's data types.
//! The specified token is always token0. ExactIn sells it, ExactOut buys it.
use num_bigint::BigUint;
use std::sync::OnceLock;

const Q96: u128 = 1 << 96;
// Common denominator for Q96 prices and the V2 root prices 1 and 10^-6.
const D: u128 = Q96 * 1_000_000;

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
pub(super) enum Route {
    // Reserves are (L*k, L/k), with k chosen from the token decimal counts.
    V2 {
        l: u128,
        k: u128,
    },
    // Q96 prices before the trade, at the first initialized tick and at
    // the far end of the wide position. No intervening bitmap word stops.
    V3 {
        start: u128,
        tick: u128,
        end: u128,
        wide: u128,
        narrow: u128,
    },
}

impl Route {
    // Return (token1 atoms, traded beyond an initialized tick).
    pub(super) fn quote(self, out: bool, q: u128) -> (u128, bool) {
        if q == 0 {
            return (0, false);
        }
        match self {
            Self::V2 { l, k } => {
                let (x, y) = (l * k, l / k);
                let n = BigUint::from(q) * y;
                // Reserve-only Uniswap V2: minimal payment satisfying the
                // fee-adjusted invariant, including exact divisibility.
                let value = if out {
                    ceil(n * 1000u32, ((x - q) * 997).into())
                } else {
                    n * 997u32 / (x * 1000 + q * 997)
                };
                (atoms(value), false)
            }
            Self::V3 {
                start,
                tick,
                end,
                wide,
                narrow,
            } => {
                let mut remaining = q;
                let mut value = 0;
                for (a, b, l) in [(start, tick, wide + narrow), (tick, end, wide)] {
                    // SwapMath.computeSwapStep. Reaching b takes a rounded-up
                    // token0 input plus fee, or yields a rounded-down output.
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
                        // SqrtPriceMath rounds the new root price UP for both
                        // adding and removing token0. The fixture products fit
                        // uint256, so the overflow fallback is never applicable.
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
                        // Round token1 up *before* charging the per-step fee.
                        (atoms(ceil(dy, Q96.into())) * 1000).div_ceil(997)
                    } else {
                        atoms(dy / Q96)
                    };
                    if remaining <= capacity {
                        return (value, a == tick);
                    }
                    remaining -= capacity;
                }
                panic!("trade exhausted the wide position");
            }
        }
    }

    // Continuous segments traversed to marginal root price t/D. Extending
    // the last position indefinitely only relaxes the real capacity limit.
    fn segments(self, out: bool, t: u128) -> [(u128, u128, u128); 2] {
        let stop = |u: u128| if out { t.max(u) } else { t.min(u) };
        match self {
            Self::V2 { l, k } => [(D / k, stop(D / k), l), (1, 1, 0)],
            Self::V3 {
                start,
                tick,
                wide,
                narrow,
                ..
            } => {
                let u = start * 1_000_000;
                let b = tick * 1_000_000;
                let v = stop(u);
                [
                    (u, v.clamp(u.min(b), u.max(b)), wide + narrow),
                    (b, stop(b), wide),
                ]
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Case {
    pub total: u128,
    pub out: bool,
    pub routes: Vec<Route>,
}

impl Case {
    pub(super) fn better(&self, a: u128, b: u128) -> bool {
        if self.out {
            a < b
        } else {
            a > b
        }
    }

    // Write x for specified token0 and y for objective token1, f=997/1000.
    // For one segment u/D -> v/D with liquidity L and h=|u-v|, the raw
    // amounts are L*D*h/(uv) and L*h/D. Divide the *input* by f. Thus dy/dx
    // is f*(v/D)^2 (decreasing, ExactIn) or (v/D)^2/f (increasing, ExactOut).
    // Marginals agree across initialized ticks even when L jumps. Integer
    // steps pay >= continuous input and get <= continuous output at their
    // actual endpoints, so the same supporting-line inequality applies.
    //
    // Stop all curves at t/D, clipping inactive routes to zero. With m the
    // common marginal, sum y is <= (ExactIn) or >= (ExactOut)
    //   m*total + sum(y_i - m*x_i).
    // On denominator 1000*D^2 (in) or 997*D^2 (out), the magnitude of each
    // segment's intercept numerator is 1000*L*D*h*|uv-t^2|/(uv). Round it
    // UP, since we add it for the upper bound and subtract for the lower.
    // Bisection and per-segment floors only locate a useful t and integer
    // search center. Neither approximation is used to compute an intercept.
    pub(super) fn relaxation(&self) -> (u128, u128) {
        let coordinates = |t, with_intercepts: bool| {
            let mut penalty = BigUint::default();
            let mut demand = 0;
            let mut v3 = 0;
            for route in &self.routes {
                for (u, v, l) in route.segments(self.out, t) {
                    if u == v {
                        continue;
                    }
                    let uv = BigUint::from(u) * v;
                    let n = BigUint::from(l) * D * u.abs_diff(v);
                    if with_intercepts {
                        let tt = BigUint::from(t) * t;
                        let gap = if self.out { tt - &uv } else { &uv - tt };
                        penalty += ceil(&n * gap * 1000u32, uv.clone());
                    }
                    let x = if self.out {
                        atoms(n / uv)
                    } else {
                        atoms(n * 1000u32 / (uv * 997u32))
                    };
                    demand += x;
                    if matches!(route, Route::V3 { .. }) {
                        v3 += x;
                    }
                }
            }
            (demand, v3, penalty)
        };
        let (mut near, mut far) = if self.out { (1, 2 * D) } else { (2 * D, 1) };
        while near.abs_diff(far) > 1 {
            let t = (near + far) / 2;
            if coordinates(t, false).0 <= self.total {
                near = t;
            } else {
                far = t;
            }
        }
        let (_, center, penalty) = coordinates(near, true);
        let base = BigUint::from(near) * near * self.total;
        let d2 = BigUint::from(D) * D;
        let bound = if self.out {
            (base * 1000u32 - penalty) / (d2 * 997u32)
        } else {
            ceil(base * 997u32 + penalty, d2 * 1000u32)
        };
        (atoms(bound), center)
    }

    // Probe the V3 marginal allocation and both endpoints (in particular,
    // skipping the fixed tick-rounding cost may win on tiny trades). For
    // fixed V3 size the V2 pools have identical initial prices, so their
    // continuous optimum divides the residual in proportion to liquidity.
    pub(super) fn local(&self, center: u128) -> (u128, Vec<u128>) {
        let around = |x: u128| x.saturating_sub(8)..=(x + 8).min(self.total);
        let mut best = None;
        let last = self.routes.len() - 1;
        for a in around(center).chain([0, self.total]) {
            let va = self.routes[0].quote(self.out, a).0;
            let choices =
                if let [_, Route::V2 { l, .. }, Route::V2 { l: r, .. }] = self.routes.as_slice() {
                    around(atoms(BigUint::from(self.total - a) * l / (l + r)))
                } else {
                    0..=0
                };
            for b in choices.take_while(|b| a + b <= self.total) {
                let vb = self.routes[1].quote(self.out, b).0;
                let c = self.total - a - b;
                let vc = self.routes[last].quote(self.out, c).0;
                if (a > 0 && va == 0) || (b > 0 && vb == 0) || (c > 0 && vc == 0) {
                    continue;
                }
                let value = va + vb + vc;
                if best
                    .as_ref()
                    .is_none_or(|&(prev, _)| self.better(value, prev))
                {
                    let plan = if last == 2 { vec![a, b, c] } else { vec![a, c] };
                    best = Some((value, plan));
                }
            }
        }
        best.unwrap()
    }

    // Exhaust every ordered cumulative-floor partition, including omitted
    // routes. With parts=total this is the full integer simplex. Cache the
    // two possible atom counts for each grid width before the nested loops.
    pub(super) fn grid(&self, parts: u128) -> u128 {
        let floor = |i| self.total * i / parts;
        let table: Vec<Vec<_>> = self
            .routes
            .iter()
            .map(|r| {
                (0..=parts)
                    .map(|i| {
                        let lo = floor(i);
                        let hi = (self.total * i).div_ceil(parts);
                        let lower = r.quote(self.out, lo).0;
                        [
                            lower,
                            if lo == hi {
                                lower
                            } else {
                                r.quote(self.out, hi).0
                            },
                        ]
                    })
                    .collect()
            })
            .collect();
        let value = |r: usize, i: u128, j: u128| {
            let extra = floor(j) - floor(i) - floor(j - i);
            table[r][(j - i) as usize][extra as usize]
        };
        let mut best = value(0, 0, parts);
        for a in 0..self.routes.len() {
            for b in 0..self.routes.len() {
                if a == b {
                    continue;
                }
                // With equal integer widths, every permutation has the
                // same set of allocations because these pools are disjoint.
                if self.total.is_multiple_of(parts) && (a, b) != (0, 1) {
                    continue;
                }
                for i in 0..=parts {
                    let va = value(a, 0, i);
                    if i > 0 && va == 0 {
                        continue;
                    }
                    let min_j = if self.routes.len() == 3 { i } else { parts };
                    for j in min_j..=parts {
                        let vb = value(b, i, j);
                        if j > i && vb == 0 {
                            continue;
                        }
                        let mut sum = va + vb;
                        if j < parts {
                            let vc = value(3 - a - b, j, parts);
                            if vc == 0 {
                                continue;
                            }
                            sum += vc;
                        }
                        if self.better(sum, best) {
                            best = sum;
                        }
                    }
                }
            }
        }
        best
    }
}
