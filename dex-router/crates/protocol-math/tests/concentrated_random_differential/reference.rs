//! Independent integer pricing for static pools. The only input is a generated
//! Curve. No domain conversion, tick, validation, or swap functions are used.
use super::{Curve, Protocol, Protocol::*, VAULT};
use num_bigint::BigUint as N;
use num_traits::{CheckedSub, One, Zero};
use std::sync::OnceLock;

const MILLION: u32 = 1_000_000;

fn ceil(n: N, d: &N) -> N {
    (n + d - 1u32) / d
}
fn distance(a: &N, b: &N) -> N {
    a.max(b) - a.min(b)
}

// Derive 1.0001^(+/- 2^i / 2) independently, with >200 guard bits.
// TickMath.sol uses nearest Q128 factors. Orca cc683ec9 tick_math.rs
// uses floor Q96 for positive and floor Q64 for negative exponents.
fn factors(bits: usize, positive: bool) -> Vec<N> {
    let (num, den) = if positive {
        (10001u32, 10000u32)
    } else {
        (10000, 10001)
    };
    let mut power = ((N::from(num) << 768usize) / den).sqrt();
    let round = if bits == 128 {
        N::one() << (383 - bits)
    } else {
        N::zero()
    };
    (0..20)
        .map(|_| {
            let coefficient = (&power + &round) >> (384 - bits);
            power = (&power * &power) >> 384usize;
            coefficient
        })
        .collect()
}

// Raydium 6d7a0f82 libraries/tick_math.rs::get_sqrt_price_at_tick
// specifies these quantized constants, distinct from floor Q64.
const RAY: [u64; 19] = [
    0xfffcb933bd6fb800,
    0xfff97272373d4000,
    0xfff2e50f5f657000,
    0xffe5caca7e10f000,
    0xffcb9843d60f7000,
    0xff973b41fa98e800,
    0xff2ea16466c9b000,
    0xfe5dee046a9a3800,
    0xfcbe86c7900bb000,
    0xf987a7253ac65800,
    0xf3392b0822bb6000,
    0xe7159475a2caf000,
    0xd097f3bdfd2f2000,
    0xa9f746462d9f8000,
    0x70d869a156f31c00,
    0x31be135f97ed3200,
    0x09aa508b5b85a500,
    0x005d6af8dedc582c,
    0x00002216e584f5fa,
];

impl Protocol {
    pub fn price(self, tick: i32) -> N {
        static UNI: OnceLock<Vec<N>> = OnceLock::new();
        static POS: OnceLock<Vec<N>> = OnceLock::new();
        static NEG: OnceLock<Vec<N>> = OnceLock::new();
        static CLMM: OnceLock<Vec<N>> = OnceLock::new();
        let (table, bits) = match self {
            V3 | Aerodrome => (UNI.get_or_init(|| factors(128, false)), 128usize),
            Orca if tick > 0 => (POS.get_or_init(|| factors(96, true)), 96),
            Orca => (NEG.get_or_init(|| factors(64, false)), 64),
            Ray => (CLMM.get_or_init(|| RAY.map(N::from).into()), 64),
        };
        let mut n = tick.unsigned_abs();
        let mut ratio = N::one() << bits;
        while n != 0 {
            ratio = (ratio * &table[n.trailing_zeros() as usize]) >> bits;
            n &= n - 1;
        }
        if tick > 0 && self != Orca {
            ratio = ((N::one() << (2 * bits)) - 1u32) / ratio;
        }
        match self {
            V3 | Aerodrome => ceil(ratio, &(N::one() << 32usize)),
            Orca if tick > 0 => ratio >> 32usize,
            _ => ratio,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Quote {
    pub input: N,
    pub output: N,
    pub price: N,
    pub tick: i32,
    pub liquidity: N,
    pub fees: Vec<N>,
    pub protocol: N,
    pub growth: N,
    pub boundary: bool,
}

pub struct Path<'a> {
    pool: &'a Curve,
    left: bool,
    out_fee: bool,
    shift: usize,
    ends: Vec<(i32, N, i128)>,
}

impl<'a> Path<'a> {
    pub fn new(pool: &'a Curve, left: bool) -> Self {
        let p = pool.protocol;
        let mut ends = Vec::new();
        let mut ticks = pool.ticks.clone();
        if left {
            ticks.reverse();
        }
        let mut cursor = pool.tick;
        for (t, net) in ticks.into_iter().filter(|(t, _)| (*t <= pool.tick) == left) {
            // TickBitmap.nextInitializedTickWithinOneWord also rounds fees at
            // empty word edges. Solana arrays here contain the entire curve.
            if p.is_v3() {
                loop {
                    let search = cursor.div_euclid(pool.spacing) + i32::from(!left);
                    let edge =
                        (search.div_euclid(256) * 256 + if left { 0 } else { 255 }) * pool.spacing;
                    if (left && edge <= t) || (!left && edge >= t) {
                        break;
                    }
                    ends.push((edge, p.price(edge), 0));
                    cursor = edge - i32::from(left);
                }
            }
            let mut target = p.price(t);
            if t.abs() == p.max_tick() && p != Orca {
                if left {
                    target += 1u32;
                } else {
                    target -= 1u32;
                }
            }
            ends.push((t, target, net));
            cursor = t - i32::from(left);
        }
        Self {
            pool,
            left,
            out_fee: pool.fee_token0 == Some(!left),
            shift: if p.is_v3() { 96 } else { 64 },
            ends,
        }
    }

    // SqrtPriceMath.sol, Whirlpool token_math.rs and Raydium liquidity_math.rs:
    // curve reserves are L*Q/P and L*P/Q. Pool rounds debits up, credits down.
    fn amounts(&self, q: &Quote, price: &N) -> (N, N) {
        let distance = distance(&q.price, price);
        let product = &q.liquidity * distance;
        let n = &product << self.shift;
        let d = &q.price * price;
        if self.left {
            (ceil(n, &d), product >> self.shift)
        } else {
            (ceil(product, &(N::one() << self.shift)), n / d)
        }
    }

    fn gross(&self, n: &N) -> N {
        ceil(n * MILLION, &N::from(MILLION - self.pool.fee))
    }
    fn net(&self, n: &N) -> N {
        n * (MILLION - self.pool.fee) / MILLION
    }

    // Solve the reserve equations for P'. Token 0 requires ceil(P'),
    // token 1 floor(P'), including when the fixed amount is a withdrawal.
    fn partial(&self, q: &Quote, n: &N, exact_in: bool) -> Option<N> {
        if n.is_zero() {
            return Some(q.price.clone());
        }
        if self.left == exact_in {
            let lq = &q.liquidity << self.shift;
            let change = n * &q.price;
            let d = if exact_in {
                &lq + change
            } else {
                lq.checked_sub(&change)?
            };
            if d.is_zero() {
                return None;
            }
            if self.pool.protocol.is_v3() && d.bits() > 256 {
                // SqrtPriceMath.getNextSqrtPriceFromAmount0RoundingUp fallback.
                return Some(ceil(lq.clone(), &(&lq / &q.price + n)));
            }
            let numerator = &lq * &q.price;
            if self.pool.protocol == Orca && numerator.bits() > 256 {
                return None;
            }
            Some(ceil(numerator, &d))
        } else {
            let reserve = &q.liquidity * &q.price;
            let change = n << self.shift;
            let next = if exact_in {
                reserve + change
            } else {
                reserve.checked_sub(&change)?
            };
            Some(next / &q.liquidity)
        }
    }

    fn start(&self) -> Quote {
        Quote {
            price: self.pool.price.clone(),
            tick: self.pool.tick,
            liquidity: N::from(self.pool.liquidity),
            ..Quote::default()
        }
    }

    // Near the Solana price extrema, even one input atom can buy more
    // than the available vault. An ExactOut cap may still allow a tiny trade.
    pub fn exceeds_output_limit(&self, input: &N) -> bool {
        let start = self.start();
        let available = if self.out_fee {
            input.clone()
        } else {
            self.net(input)
        };
        let target = &self.ends[0].1;
        let Some(next) = self.partial(&start, &available, true) else {
            return false;
        };
        if &next < target.min(&start.price) || &next > target.max(&start.price) {
            return false;
        }
        let output = self.amounts(&start, &next).1;
        output.bits() > 64
            || (if self.out_fee {
                self.net(&output)
            } else {
                output
            }) > N::from(VAULT)
    }

    fn cross(&self, q: &mut Quote, t: i32, net: i128) {
        // liquidityNet is defined for moving right. A left crossing
        // leaves the cursor one tick below even at exact exhaustion.
        let change = N::from(net.unsigned_abs());
        if self.left == (net > 0) {
            q.liquidity -= change;
        } else {
            q.liquidity += change;
        }
        q.tick = t - i32::from(self.left);
    }

    // Cumulative amounts exactly exhausting each successive interval.
    pub fn boundaries(&self) -> Vec<(N, N)> {
        let mut q = self.start();
        self.ends
            .iter()
            .map(|(t, target, net)| {
                let (a, b) = self.amounts(&q, target);
                q.input += if self.out_fee { a } else { self.gross(&a) };
                q.output += if self.out_fee { self.net(&b) } else { b };
                self.cross(&mut q, *t, *net);
                q.price.clone_from(target);
                (q.input.clone(), q.output.clone())
            })
            .collect()
    }

    pub fn quote(&self, amount: &N, exact_in: bool) -> Option<Quote> {
        let p = self.pool.protocol;
        let width = if p.is_v3() { 255 } else { 64 };
        if amount.is_zero() || amount.bits() > width {
            return None;
        }
        let mut q = self.start();
        let mut remaining = amount.clone();
        for (t, target, net) in &self.ends {
            let budget = match (exact_in, self.out_fee) {
                (true, false) => self.net(&remaining),
                (false, true) => self.gross(&remaining),
                _ => remaining.clone(),
            };
            if budget.bits() > width {
                return None;
            }
            let (a, b) = self.amounts(&q, target);
            // Orca try_get_amount_delta_a checks the shifted U256 numerator
            // even for a target we cannot afford. Raydium compute_swap treats
            // MaxTokenOverflow on EITHER side as an unreachable target.
            let shifted_bits = |to: &N| (&q.liquidity * distance(&q.price, to)).bits() + 64;
            if p == Orca && self.left == exact_in && shifted_bits(target) > 256 {
                return None;
            }
            let reachable = (p != Ray || a.bits().max(b.bits()) <= width)
                && budget >= if exact_in { a } else { b };
            let next = if reachable {
                target.clone()
            } else {
                self.partial(&q, &budget, exact_in)?
            };
            if next.is_zero()
                || (self.left && next < *target)
                || (!self.left && next > *target)
                || (p == Orca && shifted_bits(&next) > 256)
            {
                return None;
            }
            let (a, b) = self.amounts(&q, &next);
            if a.bits().max(b.bits()) > width {
                return None;
            }
            // SwapMath.computeSwap and both pinned swap_math::compute_swap:
            // partial ExactIn consumes dust. Ray's token-selected output fee
            // retains excess gross output when ExactOut caps at the target.
            let partial_in = exact_in && next != *target;
            let paid = if partial_in {
                remaining.clone()
            } else if self.out_fee {
                a.clone()
            } else {
                self.gross(&a)
            };
            let mut out = if self.out_fee {
                self.net(&b)
            } else {
                b.clone()
            };
            if !exact_in {
                out = out.min(remaining.clone());
            }
            let fee = if self.out_fee { &b - &out } else { &paid - a };
            if p == Orca && !q.liquidity.is_zero() {
                // swap_manager.calculate_fees, 25% protocol share in the pool.
                let cut = &fee / 4u32;
                q.growth += ((&fee - &cut) << 64usize) / &q.liquidity;
                q.protocol += cut;
            }
            q.fees.push(fee);
            remaining -= if exact_in { &paid } else { &out };
            q.input += paid;
            q.output += out;
            q.boundary = next == *target && (p == Orca || t.abs() != p.max_tick());
            if q.boundary {
                self.cross(&mut q, *t, *net);
            } else if next != q.price {
                // Greatest tick whose integer price is <= next. The interval
                // is known, so no logarithm or whole-domain search is needed.
                let (mut lo, mut hi) = (q.tick.min(*t), q.tick.max(*t) + 1);
                while hi - lo > 1 {
                    let mid = lo + (hi - lo) / 2;
                    if p.price(mid) <= next {
                        lo = mid;
                    } else {
                        hi = mid;
                    }
                }
                q.tick = lo;
            }
            q.price = next;
            if remaining.is_zero() {
                if !p.is_v3()
                    && (q.output.is_zero()
                        || q.output > N::from(VAULT)
                        || q.input > N::from(u64::MAX - VAULT))
                {
                    return None;
                }
                return Some(q);
            }
            assert_eq!(&q.price, target);
        }
        // No further initialized liquidity or price proof. The public
        // quote promises a full fill, even if a manager allows a partial.
        None
    }
}
