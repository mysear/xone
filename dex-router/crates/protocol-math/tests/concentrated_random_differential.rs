//! Fixed-seed differential against a test-only integer model, without a
//! recorded quote corpus. Each protocol runs independently for easy replay.
#[path = "concentrated_random_differential/pools.rs"]
mod pools;
#[path = "concentrated_random_differential/reference.rs"]
mod reference;

use num_bigint::BigUint as N;
use num_traits::{One, Zero};
use reference::{Path, Quote};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{Amount, Pool};
use xone_protocol_math::{orca, raydium_clmm, v3};
use Protocol::*;

const VAULT: u64 = u64::MAX / 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    V3,
    /// Aerodrome Slipstream's static profile uses the same CL tick math as V3.
    Aerodrome,
    Orca,
    Ray,
}
impl Protocol {
    fn is_v3(self) -> bool {
        matches!(self, V3 | Aerodrome)
    }

    fn max_tick(self) -> i32 {
        if self.is_v3() {
            887272
        } else {
            443636
        }
    }
}

#[derive(Debug)]
struct Curve {
    protocol: Protocol,
    tick: i32,
    spacing: i32,
    price: N,
    liquidity: u128,
    ticks: Vec<(i32, i128)>,
    fee: u32,
    fee_token0: Option<bool>,
}

// SplitMix64. Keep the seed and stream independent of platform word size.
struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut x = self.0;
        x = (x ^ (x >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        x = (x ^ (x >> 27)).wrapping_mul(0x94d049bb133111eb);
        x ^ (x >> 31)
    }

    fn curve(&mut self, protocol: Protocol, i: usize) -> Curve {
        // V3 caps the gross at each tick, hence the largest legal active
        // liquidity is bounded by half the ticks funding each side. Fill
        // every pair at the largest factory spacing to approach that bound.
        if protocol.is_v3() && i == 40 {
            let spacing = 16383;
            let count = protocol.max_tick() / spacing;
            let cap = u128::MAX / (2 * count + 1) as u128;
            let ticks = (-count..=count)
                .filter(|&t| t != 0)
                .map(|t| {
                    (
                        t * spacing,
                        if t < 0 { cap as i128 } else { -(cap as i128) },
                    )
                })
                .collect();
            return Curve {
                protocol,
                tick: 0,
                spacing,
                price: protocol.price(0),
                liquidity: cap * count as u128,
                ticks,
                fee: 3000,
                fee_token0: None,
            };
        }
        let spacing = match protocol {
            V3 | Aerodrome => 1,
            Orca => 64,
            Ray => 16,
        };
        let max = protocol.max_tick() / spacing;
        let base = match i % 12 {
            0 => -max + 2,
            1 => max - 3,
            2 => -1,
            3 => 0,
            _ => (self.next() % (80_000 / spacing as u64)) as i32 - 40_000 / spacing,
        };
        let tick = base * spacing + (self.next() % spacing as u64) as i32;
        let lo = protocol.price(tick);
        let gap = protocol.price(tick + 1) - &lo;
        let price = match i % 7 {
            0 => lo,
            1 => lo + gap - 1u32,
            _ => lo + ((gap * self.next()) >> 64usize),
        };
        let cap = match protocol {
            // The deployed Slipstream factory bounds the pool fee to 10%.
            Aerodrome => 100_000,
            Orca => 60_000,
            _ => 999_999,
        };
        let fee = match i % 8 {
            0 => 0,
            1 => cap,
            2 => 1,
            _ => (self.next() % u64::from(cap)) as u32,
        };
        let fee_token0 = match (protocol, i % 4) {
            (Ray, 2) => Some(true),
            (Ray, 3) => Some(false),
            _ => None,
        };
        // Build five finite ranges by specifying positive interval depths.
        // Adjacent differences are signed and sum to zero. Empty intervals
        // still cost a crossing but no tokens. V3 caps gross per tick, while
        // Solana can reach u128::MAX-1 with two i128::MAX contributions.
        let random = |n: u64| 1_000_000 + u128::from(n % 1_000_000_000_000_000);
        let mut depths = [0; 7];
        for d in &mut depths[1..6] {
            *d = random(self.next());
        }
        match i % 12 {
            2 => depths[3] = 1,
            3 => {
                depths[2] = 0;
                depths[4] = 0;
            }
            4 if protocol.is_v3() => {
                let cap = u128::MAX / 1_774_545;
                depths = [0, cap, 2 * cap, 3 * cap, 2 * cap, cap, 0];
            }
            4 => {
                let cap = i128::MAX as u128;
                depths = [0, 1, cap, 2 * cap, cap, 1, 0];
            }
            5 => depths[3] = u128::from(u64::MAX) - u128::from(self.next() % 10_000),
            _ => {}
        }
        let ticks = depths
            .windows(2)
            .enumerate()
            .filter_map(|(j, pair)| {
                let net = i128::try_from(pair[1].abs_diff(pair[0])).unwrap();
                // Straddle word edges without initializing the edge itself.
                let offset = if protocol.is_v3() && i % 12 == 9 {
                    [-255, -254, 0, 1, 254, 255][j]
                } else {
                    j as i32 - 2
                };
                let tick = (base + offset) * spacing;
                (net != 0).then_some((tick, if pair[1] > pair[0] { net } else { -net }))
            })
            .collect();
        Curve {
            protocol,
            tick,
            spacing,
            price,
            liquidity: depths[3],
            ticks,
            fee,
            fee_token0,
        }
    }
}

struct Trial<'a> {
    curve: &'a Curve,
    pool: &'a Pool,
    path: Path<'a>,
    left: bool,
}

impl Trial<'_> {
    fn check(&self, n: &N, exact_in: bool) -> Option<Quote> {
        let left = self.left;
        let pool = self.pool;
        let amount = Amount(n.clone());
        let curve = self.curve;
        let expected = self.path.quote(n, exact_in);
        let mut fees = Vec::new();
        let result = match (curve.protocol, exact_in) {
            (V3, _) => {
                let f = if exact_in {
                    v3::quote_exact_in_with_trace
                } else {
                    v3::quote_exact_out_with_trace
                };
                f(pool, &amount, left).map(|(q, steps)| {
                    fees = steps.into_iter().map(|s| s.fee_amount).collect();
                    q
                })
            }
            (Aerodrome, _) => {
                // Keep the step trace for the independent fee assertion, and
                // also require the public dispatcher to return the same swap.
                let dispatched = if exact_in {
                    xone_protocol_math::quote_exact_in(pool, &amount, left)
                } else {
                    xone_protocol_math::exact_out::quote_exact_out(pool, &amount, left).map(|q| {
                        xone_protocol_math::Swap {
                            amount_out: q.amount_out,
                            consumed_in: q.amount_in,
                            remaining_in: Amount::zero(),
                            next_pool: q.next_pool,
                        }
                    })
                };
                let f = if exact_in {
                    v3::quote_exact_in_with_trace
                } else {
                    v3::quote_exact_out_with_trace
                };
                let traced = f(pool, &amount, left).map(|(q, steps)| {
                    fees = steps.into_iter().map(|s| s.fee_amount).collect();
                    q
                });
                match (&dispatched, &traced) {
                    (Ok(public), Ok(trace)) => {
                        assert_eq!(public.amount_out, trace.amount_out);
                        assert_eq!(public.consumed_in, trace.consumed_in);
                        assert_eq!(public.remaining_in, trace.remaining_in);
                        assert_eq!(public.next_pool, trace.next_pool);
                    }
                    (Err(public), Err(trace)) => assert_eq!(public.0, trace.0),
                    (public, trace) => panic!(
                        "Aerodrome dispatcher/trace mismatch exact_in={exact_in}: {public:?} vs {trace:?}"
                    ),
                }
                traced
            }
            (Orca, true) => orca::quote_exact_in(pool, &amount, left),
            (Orca, false) => orca::quote_exact_out(pool, &amount, left),
            (Ray, true) => raydium_clmm::quote_exact_in(pool, &amount, left),
            (Ray, false) => raydium_clmm::quote_exact_out(pool, &amount, left),
        };
        let (r,q) = match (expected,result) {
            (None,Err(_)) => return None,
            (Some(r),Ok(q)) => (r,q),
            (None,Ok(q)) => panic!("{curve:?} left={left} exact_in={exact_in} n={n}: expected rejection, got {:?} -> {:?}", q.consumed_in,q.amount_out),
            (Some(r),Err(e)) => panic!("{curve:?} left={left} exact_in={exact_in} n={n}: expected {r:?}, got {e:?}"),
        };
        assert_eq!(q.remaining_in, Amount::zero());
        assert_eq!(
            (&q.consumed_in.0, &q.amount_out.0),
            (&r.input, &r.output),
            "{curve:?} left={left} exact_in={exact_in} n={n}"
        );
        let next = q.next_pool;
        let (price, tick, liquidity) = match curve.protocol {
            V3 | Aerodrome => {
                let s = next.v3.as_ref().unwrap();
                assert_eq!(
                    fees, r.fees,
                    "{curve:?} left={left} exact_in={exact_in} n={n}"
                );
                (&s.sqrt_price_x96, s.tick, &s.liquidity)
            }
            Orca => {
                let s = next.orca_whirlpool.as_ref().unwrap();
                let (protocol, growth) = if left {
                    (s.protocol_fee_owed0, &s.fee_growth_global0)
                } else {
                    (s.protocol_fee_owed1, &s.fee_growth_global1)
                };
                assert_eq!(
                    N::from(protocol),
                    r.protocol,
                    "{curve:?} left={left} exact_in={exact_in} n={n}"
                );
                assert_eq!(
                    growth.0,
                    &r.growth & N::from(u128::MAX),
                    "{curve:?} left={left} exact_in={exact_in} n={n}"
                );
                (&s.sqrt_price_x64, s.tick_current_index, &s.liquidity)
            }
            Ray => {
                let s = next.raydium_clmm.as_ref().unwrap();
                let fee = if curve.fee_token0.unwrap_or(left) {
                    s.protocol_fees0
                } else {
                    s.protocol_fees1
                };
                assert_eq!(
                    N::from(fee),
                    r.fees.iter().sum::<N>(),
                    "{curve:?} left={left} exact_in={exact_in} n={n}"
                );
                (&s.sqrt_price_x64, s.tick_current, &s.liquidity)
            }
        };
        assert_eq!(
            (&price.0, tick, &liquidity.0),
            (&r.price, r.tick, &r.liquidity),
            "{curve:?} left={left} exact_in={exact_in} n={n}"
        );
        Some(r)
    }
}

#[derive(Default, Debug)]
struct Counts {
    inputs: usize,
    outputs: usize,
    strict: usize,
    smaller_rejected: usize,
    plateaus: usize,
    inverse_overflows: usize,
    monotone: usize,
    crossed: usize,
}

fn run(protocol: Protocol) {
    let mut rng = Rng(0xca11_ab1e_0275_0001);
    let mut counts = [Counts::default(), Counts::default()];
    for i in 0..64 {
        let curve = rng.curve(protocol, i);
        let pool = curve.pool();
        for (c, left) in counts.iter_mut().zip([true, false]) {
            let trial = Trial {
                curve: &curve,
                pool: &pool,
                left,
                path: Path::new(&curve, left),
            };
            let edges = trial.path.boundaries();
            let (total_x, total_y) = edges.last().unwrap();
            let samples = |total: &N, first: &N, random: u64| {
                let mut values = BTreeSet::from([
                    first.clone(),
                    total.clone(),
                    total + 1u32,
                    (total * random) >> 64usize,
                ]);
                if i % 8 == 0 {
                    values.extend([
                        N::zero(),
                        N::one(),
                        N::one() << if protocol.is_v3() { 255usize } else { 64 },
                    ]);
                }
                values
            };
            let mut inputs = samples(total_x, &edges[0].0, rng.next());
            let targets = samples(total_y, &edges[0].1, rng.next());
            if i % 12 == 4 || i % 12 < 2 {
                inputs.insert(N::from(rng.next() / 2));
            }
            let mut outputs = vec![];
            for y in targets {
                if let Some(q) = trial.check(&y, false) {
                    c.outputs += 1;
                    assert_eq!(q.output, y);
                    assert!(!q.input.is_zero());
                    inputs.insert(q.input.clone());
                    inputs.insert(&q.input - 1u32);
                    outputs.push(q);
                }
            }
            // Reuse differential probes for the properties. Compare only
            // full fills, since vault, width and proof exhaustion can reject
            // a larger swap independently of the attainable output.
            let mut fills = BTreeMap::new();
            let mut previous = None;
            for x in inputs {
                if let Some(q) = trial.check(&x, true) {
                    assert_eq!(q.input, x);
                    if let Some(out) = previous {
                        assert!(q.output >= out);
                        c.monotone += 1;
                    }
                    c.inputs += 1;
                    c.crossed += usize::from(q.boundary && q.fees.len() >= 2);
                    previous = Some(q.output.clone());
                    fills.insert(x, q);
                }
            }
            for q in outputs {
                let x = &q.input;
                let y = &q.output;
                let Some(got) = fills.get(x) else {
                    assert!(
                        !protocol.is_v3() && trial.path.exceeds_output_limit(x),
                        "inverse rejected: {curve:?} left={left} {q:?}"
                    );
                    c.inverse_overflows += 1;
                    continue;
                };
                assert!(got.output >= *y);
                let less = fills.get(&(x - 1u32));
                if let Some(short) = less.filter(|s| s.output >= *y) {
                    // At equality SwapMath/compute_swap takes the entire tick.
                    // floor(deltaOut) can already equal y just BEFORE that
                    // tick. Require both independent quotes to prove this
                    // plateau; no interior or overshooting exception.
                    assert!(
                        q.boundary
                            && !short.boundary
                            && short.output == *y
                            && if left {
                                short.price > q.price
                            } else {
                                short.price < q.price
                            },
                        "{curve:?} left={left} {q:?} vs {short:?}"
                    );
                    c.plateaus += 1;
                } else if less.is_some() {
                    c.strict += 1;
                } else {
                    c.smaller_rejected += 1;
                }
            }
        }
    }
    for (c, left) in counts.iter().zip([true, false]) {
        eprintln!("{protocol:?} left={left} {c:?}");
        assert!(
            c.inputs >= 200
                && c.outputs >= 100
                && c.strict >= 60
                && c.monotone >= 150
                && c.crossed >= 30,
            "{protocol:?} left={left} {c:?}"
        );
    }
}

#[test]
fn uniswap_v3() {
    run(V3);
}
#[test]
fn aerodrome_slipstream_static() {
    run(Aerodrome);
}
#[test]
fn orca_whirlpool() {
    run(Orca);
}
#[test]
fn raydium_clmm() {
    run(Ray);
}
