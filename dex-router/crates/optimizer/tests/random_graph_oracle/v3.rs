//! Independent Uniswap V3 oracle used by the random graph test.
//!
//! The arithmetic here intentionally does not call protocol-math or domain V3
//! quote helpers.  Tick factors are derived with integer square roots so the
//! test has an independent source for the contract constants.
use super::{
    allocation_shares_pool, amount, assert_trace_values, enumerate_pairs, environment,
    for_each_allocation, leg_of, same_path, shares_pool, units, Leg, Random, BUY, SELL,
};
use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt,
    sync::{Arc, Mutex, OnceLock, RwLock},
};
use xone_domain::{
    v3::{V3BitmapWord, V3Tick},
    Amount, Pool,
};
use xone_optimizer::{
    exact_out::{optimize_with_costs, ExactOutAllocation},
    optimize_with_limits, OptimizationExecution, OptimizationLimits,
};
use xone_routing::exact_out::ExactOutSearchResult;
use xone_routing::{Budget, Graph, SearchExecution};

const MIN_TICK: i32 = -887_272;
const MAX_TICK: i32 = 887_272;
const Q96: usize = 96;
const Q128: usize = 128;
const MILLION: u64 = 1_000_000;
const V3_CONFIGS: [(i32, u64); 4] = [(1, 100), (10, 500), (60, 3_000), (200, 10_000)];
const FEES: [u64; 4] = [100, 500, 3_000, 10_000];
const SPACINGS: [i32; 4] = [1, 10, 60, 200];
const DEFAULT_V3_GRAPHS: usize = 576;
const DEFAULT_THREE_GRAPHS: usize = 304;
const MAX_SIM_POOLS: usize = 5;

#[derive(Clone, Debug)]
struct V3Sim {
    sqrt: BigUint,
    tick: i32,
    liquidity: BigUint,
    spacing: i32,
    max_steps: u32,
    fee: u64,
    words: Arc<Vec<(i32, BigUint)>>,
    ticks: Arc<Vec<(i32, i128)>>,
}

#[derive(Clone, Copy)]
struct V3Overrides {
    fee: Option<u64>,
    single_position: bool,
    small_positions: bool,
    spacing: Option<i32>,
    current: Option<i32>,
    central_liquidity: Option<u64>,
}

#[derive(Clone, Debug)]
enum SimPool {
    V2 { ra: u128, rb: u128 },
    V3 { sim: V3Sim, zero_for_one: bool },
}

#[derive(Clone, Debug)]
struct SimGraph {
    pairs: Vec<(u8, u8)>,
    pools: Vec<SimPool>,
}

#[derive(Default)]
struct Stats {
    total: usize,
    unique: usize,
    strict: usize,
    split: usize,
    shared: usize,
    infeasible: usize,
    undisclosed: usize,
    cross_tick: usize,
    word_boundary: usize,
    three: usize,
    three_shared: usize,
    v3_best: usize,
    three_v3: usize,
    three_shared_v3: usize,
    three_v3_cross: usize,
    outcomes: [usize; 3],
    amounts: HashSet<u128>,
    signatures: std::collections::HashSet<Vec<u8>>,
}

impl fmt::Debug for Stats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Stats")
            .field("total", &self.total)
            .field("unique", &self.unique)
            .field("strict", &self.strict)
            .field("split", &self.split)
            .field("shared", &self.shared)
            .field("infeasible", &self.infeasible)
            .field("undisclosed", &self.undisclosed)
            .field("cross_tick", &self.cross_tick)
            .field("word_boundary", &self.word_boundary)
            .field("three", &self.three)
            .field("three_shared", &self.three_shared)
            .field("v3_best", &self.v3_best)
            .field("three_v3", &self.three_v3)
            .field("three_shared_v3", &self.three_shared_v3)
            .field("three_v3_cross", &self.three_v3_cross)
            .field("outcomes", &self.outcomes)
            .field("amounts", &self.amounts.len())
            .finish()
    }
}

impl Stats {
    fn begin(&mut self, signature: Vec<u8>, amount: u128) -> bool {
        self.total += 1;
        static GLOBAL_SIGNATURES: OnceLock<Mutex<HashSet<Vec<u8>>>> = OnceLock::new();
        let global = GLOBAL_SIGNATURES.get_or_init(|| Mutex::new(HashSet::new()));
        let mut global = global.lock().unwrap();
        if !global.insert(signature.clone()) {
            return false;
        }
        self.signatures.insert(signature);
        self.unique += 1;
        self.amounts.insert(amount);
        true
    }

    fn outcome(&mut self, outcome: Outcome, fresh: bool) {
        self.outcomes[outcome as usize] += 1;
        if fresh {
            match outcome {
                Outcome::Strict => {}
                Outcome::Infeasible => self.infeasible += 1,
                Outcome::Undisclosed => self.undisclosed += 1,
            }
        }
    }

    fn add(&mut self, other: &Self) {
        self.total += other.total;
        self.strict += other.strict;
        self.split += other.split;
        self.shared += other.shared;
        self.infeasible += other.infeasible;
        self.undisclosed += other.undisclosed;
        self.cross_tick += other.cross_tick;
        self.word_boundary += other.word_boundary;
        self.three += other.three;
        self.three_shared += other.three_shared;
        self.v3_best += other.v3_best;
        self.three_v3 += other.three_v3;
        self.three_shared_v3 += other.three_shared_v3;
        self.three_v3_cross += other.three_v3_cross;
        for (outcome, count) in self.outcomes.iter_mut().zip(other.outcomes) {
            *outcome += count;
        }
        self.amounts.extend(other.amounts.iter().copied());
        self.signatures.extend(other.signatures.iter().cloned());
        self.unique = self.signatures.len();
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Strict,
    Infeasible,
    Undisclosed,
}

#[derive(Default)]
struct ShardSummary {
    sold: Stats,
    bought: Stats,
    finished: usize,
}

fn default_graphs(three: bool) -> usize {
    if three {
        DEFAULT_THREE_GRAPHS
    } else {
        DEFAULT_V3_GRAPHS
    }
}

fn record_summary(three: bool, sold: &Stats, bought: &Stats) {
    let graphs = environment(
        if three {
            "XONE_RANDOM_V3_THREE_SEEDS"
        } else {
            "XONE_RANDOM_V3_SEEDS"
        },
        default_graphs(three),
    );
    if graphs != default_graphs(three) || environment("XONE_RANDOM_GRAPH_START", 0) != 0 {
        return;
    }
    static SUMMARIES: OnceLock<Mutex<[ShardSummary; 2]>> = OnceLock::new();
    let summaries =
        SUMMARIES.get_or_init(|| Mutex::new([ShardSummary::default(), ShardSummary::default()]));
    let mut summaries = summaries.lock().unwrap();
    let summary = &mut summaries[usize::from(three)];
    summary.sold.add(sold);
    summary.bought.add(bought);
    summary.finished += 1;
    if summary.finished != 16 {
        return;
    }
    for (direction, stats) in [("exact_in", &summary.sold), ("exact_out", &summary.bought)] {
        println!(
            "v3 aggregate three={three} direction={direction} total={} unique={} strict={} split={} shared={} infeasible={} undisclosed={} outcomes={:?} amounts={} cross_tick={} word_boundary={} v3_best={} three_count={} three_v3={} three_shared={} three_shared_v3={} three_v3_cross={}",
            stats.total,
            stats.unique,
            stats.strict,
            stats.split,
            stats.shared,
            stats.infeasible,
            stats.undisclosed,
            stats.outcomes,
            stats.amounts.len(),
            stats.cross_tick,
            stats.word_boundary,
            stats.v3_best,
            stats.three,
            stats.three_v3,
            stats.three_shared,
            stats.three_shared_v3,
            stats.three_v3_cross
        );
    }
    assert!(summary.sold.unique * 100 >= summary.sold.total * 95);
    assert!(summary.bought.unique * 100 >= summary.bought.total * 95);
    assert_eq!(
        summary.sold.outcomes.iter().sum::<usize>(),
        summary.sold.total
    );
    assert_eq!(
        summary.bought.outcomes.iter().sum::<usize>(),
        summary.bought.total
    );
    assert!(summary.sold.outcomes[Outcome::Undisclosed as usize] <= summary.sold.total / 10);
    assert!(summary.bought.outcomes[Outcome::Undisclosed as usize] <= summary.bought.total / 10);
    assert!(summary.sold.amounts.len() >= 4 && summary.bought.amounts.len() >= 4);
    if three {
        assert!(
            summary.sold.strict >= 300 && summary.bought.strict >= 300,
            "three-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(
            summary.sold.three >= 50 && summary.bought.three >= 50,
            "three-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(
            summary.sold.three_shared >= 15 && summary.bought.three_shared >= 15,
            "three-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(summary.sold.v3_best >= 100 && summary.bought.v3_best >= 100);
        assert!(summary.sold.three_v3 >= 20 && summary.bought.three_v3 >= 20);
        assert!(summary.sold.three_shared_v3 >= 10 && summary.bought.three_shared_v3 >= 10);
        assert!(summary.sold.three_v3_cross >= 15 && summary.bought.three_v3_cross >= 15);
        assert!(summary.sold.cross_tick >= 60 && summary.bought.cross_tick >= 60);
    } else {
        assert!(
            summary.sold.strict >= 500 && summary.bought.strict >= 500,
            "V3 two-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(summary.sold.v3_best >= 500 && summary.bought.v3_best >= 500);
        assert!(
            summary.sold.split >= 100 && summary.bought.split >= 100,
            "V3 two-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(
            summary.sold.shared >= 50 && summary.bought.shared >= 50,
            "V3 two-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(
            summary.sold.cross_tick >= 100 && summary.bought.cross_tick >= 100,
            "V3 two-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
        assert!(
            summary.sold.word_boundary >= 30 && summary.bought.word_boundary >= 30,
            "V3 two-leg aggregate sold={:?} bought={:?}",
            summary.sold,
            summary.bought
        );
    }
}

#[derive(Clone, Copy, Debug)]
struct Plan {
    value: u128,
    legs: [Option<(usize, u128)>; 3],
}

fn ceil_div(n: &BigUint, d: &BigUint) -> BigUint {
    (n + d - BigUint::one()) / d
}

fn isqrt(n: &BigUint) -> BigUint {
    if n.is_zero() {
        return BigUint::zero();
    }
    let mut x = BigUint::one() << ((n.bits() as usize).div_ceil(2));
    loop {
        let y = (&x + n / &x) >> 1usize;
        if y >= x {
            return x;
        }
        x = y;
    }
}

fn tick_factor(bit: usize) -> BigUint {
    let numerator = BigUint::from(10_000u32).pow(2u32.pow(bit as u32));
    let denominator = BigUint::from(10_001u32).pow(2u32.pow(bit as u32));
    let scaled = (numerator << 276usize) / denominator;
    (isqrt(&scaled) + BigUint::from(512u32)) >> 10usize
}

fn factors() -> &'static [BigUint] {
    use std::sync::OnceLock;
    static FACTORS: OnceLock<Vec<BigUint>> = OnceLock::new();
    FACTORS.get_or_init(|| (0..20).map(tick_factor).collect())
}

fn sqrt_ratio_at_tick_raw(tick: i32) -> BigUint {
    assert!((MIN_TICK..=MAX_TICK).contains(&tick));
    let mut ratio = BigUint::one() << Q128;
    let abs = tick.unsigned_abs();
    for (bit, factor) in factors().iter().enumerate() {
        if abs & (1 << bit) != 0 {
            ratio = (ratio * factor) >> Q128;
        }
    }
    if tick > 0 {
        ratio = ((BigUint::one() << 256usize) - BigUint::one()) / ratio;
    }
    let remainder = &ratio & ((BigUint::one() << 32usize) - BigUint::one());
    (ratio >> 32usize) + BigUint::from(u8::from(!remainder.is_zero()))
}

fn sqrt_ratio_at_tick(tick: i32) -> BigUint {
    static CACHE: OnceLock<RwLock<HashMap<i32, BigUint>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| RwLock::new(HashMap::new()));
    if let Some(value) = cache.read().unwrap().get(&tick) {
        return value.clone();
    }
    let value = sqrt_ratio_at_tick_raw(tick);
    cache.write().unwrap().insert(tick, value.clone());
    value
}

fn tick_at_sqrt_ratio(sqrt: &BigUint) -> i32 {
    // Use a floating estimate only to choose a narrow integer bracket. The
    // final comparisons remain exact integer TickMath operations.
    let q96 = (1u128 << 63) as f64 * (1u128 << 33) as f64;
    let ratio = sqrt.to_f64().unwrap_or(q96) / q96;
    let estimate = (2.0 * ratio.ln() / 0.00009999500033330834).floor() as i32;
    let mut tick = estimate.clamp(MIN_TICK + 1, MAX_TICK - 1);
    while tick > MIN_TICK && sqrt_ratio_at_tick(tick) > *sqrt {
        tick -= 1;
    }
    while tick + 1 < MAX_TICK && sqrt_ratio_at_tick(tick + 1) <= *sqrt {
        tick += 1;
    }
    tick
}

fn amount0_delta(a: &BigUint, b: &BigUint, l: &BigUint, up: bool) -> BigUint {
    let (lo, hi) = if a <= b { (a, b) } else { (b, a) };
    let n = (l << Q96) * (hi - lo);
    let d = hi * lo;
    if up {
        ceil_div(&n, &d)
    } else {
        n / d
    }
}

fn amount1_delta(a: &BigUint, b: &BigUint, l: &BigUint, up: bool) -> BigUint {
    let diff = if a <= b { b - a } else { a - b };
    let n = l * diff;
    let q96 = BigUint::one() << Q96;
    if up {
        ceil_div(&n, &q96)
    } else {
        n / q96
    }
}

fn next_price(sqrt: &BigUint, l: &BigUint, amount: &BigUint, zero: bool) -> BigUint {
    if zero {
        let numerator = l << Q96;
        let product = amount * sqrt;
        let denominator = &numerator + &product;
        if product.bits() <= 256 && denominator.bits() <= 256 {
            ceil_div(&(&numerator * sqrt), &denominator)
        } else {
            ceil_div(&numerator, &(&numerator / sqrt + amount))
        }
    } else {
        sqrt + ((amount << Q96) / l)
    }
}

fn next_price_from_output(
    sqrt: &BigUint,
    l: &BigUint,
    amount: &BigUint,
    zero: bool,
) -> Option<BigUint> {
    if zero {
        let quotient = ceil_div(&(amount << Q96), l);
        (sqrt > &quotient).then(|| sqrt - quotient)
    } else {
        let numerator = l << Q96;
        let product = amount * sqrt;
        (numerator > product).then(|| ceil_div(&(&numerator * sqrt), &(&numerator - product)))
    }
}

fn next_tick(v: &V3Sim, tick: i32, zero: bool) -> Option<(i32, bool)> {
    let compressed = tick.div_euclid(v.spacing) + i32::from(!zero);
    let pos = compressed.div_euclid(256);
    let bit = compressed.rem_euclid(256);
    let bitmap = v.words.iter().find(|(p, _)| *p == pos)?.1.clone();
    if zero {
        let mut found = None;
        for b in (0..=bit).rev() {
            if bitmap.bit(b as u64) {
                found = Some(b);
                break;
            }
        }
        Some((
            (pos * 256 + found.unwrap_or(0)) * v.spacing,
            found.is_some(),
        ))
    } else {
        let mut found = None;
        for b in bit..256 {
            if bitmap.bit(b as u64) {
                found = Some(b);
                break;
            }
        }
        Some((
            (pos * 256 + found.unwrap_or(255)) * v.spacing,
            found.is_some(),
        ))
    }
}

fn cross_liquidity(l: &BigUint, net: i128, zero: bool) -> Option<BigUint> {
    let magnitude = BigUint::from(net.unsigned_abs());
    let subtract = (net < 0) ^ zero;
    if subtract {
        (l >= &magnitude).then(|| l - magnitude)
    } else {
        Some(l + magnitude)
    }
}

fn quote_v3(
    v: &V3Sim,
    amount: u128,
    zero: bool,
    exact_out: bool,
) -> Option<(u128, V3Sim, bool, bool)> {
    let mut v = v.clone();
    let mut remaining = BigUint::from(amount);
    let mut total = BigUint::zero();
    let million = BigUint::from(MILLION);
    let fee = BigUint::from(v.fee);
    let factor = &million - &fee;
    let mut steps = 0;
    let mut crossed = false;
    let mut boundary = false;
    while !remaining.is_zero() {
        if steps >= v.max_steps {
            return None;
        }
        steps += 1;
        let start_sqrt = v.sqrt.clone();
        let (next, initialized) = next_tick(&v, v.tick, zero)?;
        let tick_sqrt = sqrt_ratio_at_tick(next.clamp(MIN_TICK, MAX_TICK));
        let limit = if zero {
            sqrt_ratio_at_tick(MIN_TICK) + BigUint::one()
        } else {
            sqrt_ratio_at_tick(MAX_TICK) - BigUint::one()
        };
        let target = if zero {
            tick_sqrt.clone().max(limit.clone())
        } else {
            tick_sqrt.clone().min(limit.clone())
        };
        if (zero && target > v.sqrt) || (!zero && target < v.sqrt) {
            return None;
        }
        let (next_sqrt, consumed, received, fee_amount) = if exact_out {
            let available = if zero {
                amount1_delta(&target, &v.sqrt, &v.liquidity, false)
            } else {
                amount0_delta(&v.sqrt, &target, &v.liquidity, false)
            };
            let next_sqrt = if remaining >= available {
                target.clone()
            } else {
                next_price_from_output(&v.sqrt, &v.liquidity, &remaining, zero)?
            };
            let consumed = if zero {
                amount0_delta(&next_sqrt, &v.sqrt, &v.liquidity, true)
            } else {
                amount1_delta(&v.sqrt, &next_sqrt, &v.liquidity, true)
            };
            let received = if next_sqrt == target {
                available
            } else if zero {
                amount1_delta(&next_sqrt, &v.sqrt, &v.liquidity, false)
            } else {
                amount0_delta(&v.sqrt, &next_sqrt, &v.liquidity, false)
            }
            .min(remaining.clone());
            let fee_amount = ceil_div(&(&consumed * &fee), &factor);
            (next_sqrt, consumed, received, fee_amount)
        } else {
            let available = &remaining * &factor / &million;
            let required = if zero {
                amount0_delta(&target, &v.sqrt, &v.liquidity, true)
            } else {
                amount1_delta(&v.sqrt, &target, &v.liquidity, true)
            };
            let next_sqrt = if available >= required {
                target.clone()
            } else {
                next_price(&v.sqrt, &v.liquidity, &available, zero)
            };
            let consumed = if zero {
                amount0_delta(&next_sqrt, &v.sqrt, &v.liquidity, true)
            } else {
                amount1_delta(&v.sqrt, &next_sqrt, &v.liquidity, true)
            };
            let received = if zero {
                amount1_delta(&next_sqrt, &v.sqrt, &v.liquidity, false)
            } else {
                amount0_delta(&v.sqrt, &next_sqrt, &v.liquidity, false)
            };
            let fee_amount = if next_sqrt == target {
                ceil_div(&(&consumed * &fee), &factor)
            } else {
                remaining.clone() - &consumed
            };
            (next_sqrt, consumed, received, fee_amount)
        };
        let spent = &consumed + &fee_amount;
        if exact_out {
            total += &spent;
            remaining -= received;
        } else {
            if spent > remaining {
                return None;
            }
            remaining -= spent;
            total += received;
        }
        if next_sqrt == tick_sqrt {
            if initialized {
                let net = v.ticks.iter().find(|(t, _)| *t == next).map(|(_, n)| *n)?;
                v.liquidity = cross_liquidity(&v.liquidity, net, zero)?;
                crossed = true;
            } else {
                boundary = true;
            }
            v.tick = if zero { next - 1 } else { next };
        } else if next_sqrt != start_sqrt {
            v.tick = tick_at_sqrt_ratio(&next_sqrt);
        }
        v.sqrt = next_sqrt;
        if v.sqrt == limit && !remaining.is_zero() {
            return None;
        }
    }
    let total = total.to_u128()?;
    Some((total, v, crossed, boundary))
}

fn quote_pool(
    pool: &SimPool,
    amount: u128,
    forward: bool,
    exact_out: bool,
) -> Option<(u128, SimPool, bool, bool)> {
    match pool {
        SimPool::V2 { ra, rb } => {
            let (x, y) = if forward { (*ra, *rb) } else { (*rb, *ra) };
            if exact_out {
                if amount >= y {
                    return None;
                }
                let input = x * amount * 1000 / ((y - amount) * 997) + 1;
                let mut next = pool.clone();
                if let SimPool::V2 { ra, rb } = &mut next {
                    if forward {
                        *ra += input;
                        *rb -= amount;
                    } else {
                        *rb += input;
                        *ra -= amount;
                    }
                }
                Some((input, next, false, false))
            } else {
                let output = y * amount * 997 / (x * 1000 + amount * 997);
                if output == 0 {
                    return Some((0, pool.clone(), false, false));
                }
                let mut next = pool.clone();
                if let SimPool::V2 { ra, rb } = &mut next {
                    if forward {
                        *ra += amount;
                        *rb -= output;
                    } else {
                        *rb += amount;
                        *ra -= output;
                    }
                }
                Some((output, next, false, false))
            }
        }
        SimPool::V3 { sim, zero_for_one } => {
            let zero = if forward {
                *zero_for_one
            } else {
                !*zero_for_one
            };
            quote_v3(sim, amount, zero, exact_out)
                .filter(|(n, _, _, _)| exact_out || *n > 0)
                .map(|(n, v, c, b)| {
                    (
                        n,
                        SimPool::V3 {
                            sim: v,
                            zero_for_one: *zero_for_one,
                        },
                        c,
                        b,
                    )
                })
        }
    }
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
struct CacheKey {
    index: usize,
    state: usize,
    amount: u128,
    forward: bool,
    exact_out: bool,
}

fn state_key(pool: &SimPool) -> Vec<u8> {
    match pool {
        SimPool::V2 { ra, rb } => {
            let mut key = vec![0];
            key.extend(ra.to_le_bytes());
            key.extend(rb.to_le_bytes());
            key
        }
        SimPool::V3 { sim, .. } => {
            let mut key = vec![1];
            key.extend(sim.sqrt.to_bytes_le());
            key.extend(sim.tick.to_le_bytes());
            key.extend(sim.liquidity.to_bytes_le());
            key
        }
    }
}

#[derive(Clone, Copy)]
struct CachedQuote {
    amount: u128,
    state: usize,
    crossed: bool,
    boundary: bool,
}

type QuoteCache = HashMap<CacheKey, Option<CachedQuote>>;

struct StateArena {
    states: Vec<Vec<SimPool>>,
    indexes: Vec<HashMap<Vec<u8>, usize>>,
    base: [usize; MAX_SIM_POOLS],
}

impl StateArena {
    fn new(base: &SimGraph) -> Self {
        let mut states = Vec::with_capacity(base.pools.len());
        let mut indexes = Vec::with_capacity(base.pools.len());
        assert!(base.pools.len() <= MAX_SIM_POOLS);
        let initial = [0; MAX_SIM_POOLS];
        for pool in &base.pools {
            let key = state_key(pool);
            let mut index = HashMap::new();
            index.insert(key, 0);
            states.push(vec![pool.clone()]);
            indexes.push(index);
        }
        Self {
            states,
            indexes,
            base: initial,
        }
    }

    fn intern(&mut self, pool: usize, state: SimPool) -> usize {
        let key = state_key(&state);
        if let Some(&id) = self.indexes[pool].get(&key) {
            return id;
        }
        let id = self.states[pool].len();
        self.states[pool].push(state);
        self.indexes[pool].insert(key, id);
        id
    }
}

fn apply_leg(
    state: &mut [usize],
    arena: &mut StateArena,
    leg: Leg,
    amount: u128,
    exact_out: bool,
    cache: &mut QuoteCache,
) -> Option<(u128, bool, bool, [u128; 4])> {
    let mut values = [0u128; 4];
    let mut crossed = false;
    let mut boundary = false;
    if exact_out {
        values[leg.len as usize] = amount;
        for (reverse, &(index, forward)) in leg.hops[..leg.len as usize].iter().rev().enumerate() {
            let index = index as usize;
            let path_index = leg.len as usize - 1 - reverse;
            let key = CacheKey {
                index,
                state: state[index],
                amount: values[path_index + 1],
                forward,
                exact_out: true,
            };
            let quote = if let Some(quote) = cache.get(&key).copied() {
                quote
            } else {
                let quote = quote_pool(
                    &arena.states[index][state[index]],
                    values[path_index + 1],
                    forward,
                    true,
                )
                .map(|(amount, next, crossed, boundary)| CachedQuote {
                    amount,
                    state: arena.intern(index, next),
                    crossed,
                    boundary,
                });
                cache.insert(key, quote);
                quote
            }?;
            state[index] = quote.state;
            crossed |= quote.crossed;
            boundary |= quote.boundary;
            values[path_index] = quote.amount;
        }
        Some((values[0], crossed, boundary, values))
    } else {
        values[0] = amount;
        for (path_index, &(index, forward)) in leg.hops[..leg.len as usize].iter().enumerate() {
            let index = index as usize;
            let amount = values[path_index];
            let key = CacheKey {
                index,
                state: state[index],
                amount,
                forward,
                exact_out: false,
            };
            let quote = if let Some(quote) = cache.get(&key).copied() {
                quote
            } else {
                let quote = quote_pool(&arena.states[index][state[index]], amount, forward, false)
                    .map(|(amount, next, crossed, boundary)| CachedQuote {
                        amount,
                        state: arena.intern(index, next),
                        crossed,
                        boundary,
                    });
                cache.insert(key, quote);
                quote
            }?;
            state[index] = quote.state;
            crossed |= quote.crossed;
            boundary |= quote.boundary;
            values[path_index + 1] = quote.amount;
        }
        Some((values[leg.len as usize], crossed, boundary, values))
    }
}

fn plan_shares(plan: Plan, legs: &[Leg]) -> bool {
    let parts = plan.legs[..].iter().flatten().copied().collect::<Vec<_>>();
    allocation_shares_pool(&parts, legs)
}

fn plan_uses_v3(plan: Plan, legs: &[Leg], pools: &[SimPool]) -> bool {
    plan.legs.iter().flatten().any(|(index, _)| {
        legs[*index].hops[..legs[*index].len as usize]
            .iter()
            .any(|(pool, _)| matches!(pools[*pool as usize], SimPool::V3 { .. }))
    })
}

fn plan_shared_v3(plan: Plan, legs: &[Leg], pools: &[SimPool]) -> bool {
    let parts = plan
        .legs
        .iter()
        .flatten()
        .map(|(index, _)| *index)
        .collect::<Vec<_>>();
    for (i, &first) in parts.iter().enumerate() {
        for &second in &parts[i + 1..] {
            for &(pool, _) in &legs[first].hops[..legs[first].len as usize] {
                if matches!(pools[pool as usize], SimPool::V3 { .. })
                    && legs[second].hops[..legs[second].len as usize]
                        .iter()
                        .any(|(other, _)| *other == pool)
                {
                    return true;
                }
            }
        }
    }
    false
}

fn graph_signature(base: &SimGraph, amount: u128, exact_out: bool, max_splits: usize) -> Vec<u8> {
    let mut signature = Vec::new();
    signature.extend(amount.to_le_bytes());
    signature.push(u8::from(exact_out));
    signature.push(max_splits as u8);
    for &(a, b) in &base.pairs {
        signature.extend([a, b]);
    }
    for pool in &base.pools {
        match pool {
            SimPool::V2 { ra, rb } => {
                signature.push(0);
                signature.extend(ra.to_le_bytes());
                signature.extend(rb.to_le_bytes());
            }
            SimPool::V3 { sim, zero_for_one } => {
                signature.push(1);
                signature.push(u8::from(*zero_for_one));
                signature.extend(sim.sqrt.to_bytes_le());
                signature.extend(sim.tick.to_le_bytes());
                signature.extend(sim.liquidity.to_bytes_le());
                signature.extend(sim.spacing.to_le_bytes());
                signature.extend(sim.max_steps.to_le_bytes());
                signature.extend(sim.fee.to_le_bytes());
                for (word, bitmap) in sim.words.iter() {
                    signature.extend(word.to_le_bytes());
                    signature.extend(bitmap.to_bytes_le());
                }
                for (tick, net) in sim.ticks.iter() {
                    signature.extend(tick.to_le_bytes());
                    signature.extend(net.to_le_bytes());
                }
            }
        }
    }
    signature
}

struct StrictRecord<'a> {
    stats: &'a mut Stats,
    fresh: bool,
    best: Plan,
    legs: &'a [Leg],
    pools: &'a [SimPool],
    max_splits: usize,
    shared: bool,
    crossed: bool,
    boundary: bool,
}

fn record_strict(input: StrictRecord<'_>) {
    let StrictRecord {
        stats,
        fresh,
        best,
        legs,
        pools,
        max_splits,
        shared,
        crossed,
        boundary,
    } = input;
    if !fresh {
        return;
    }
    let uses_v3 = plan_uses_v3(best, legs, pools);
    if max_splits == 2 && !uses_v3 {
        return;
    }
    stats.strict += 1;
    if best.legs[1].is_some() {
        stats.split += 1;
        if shared {
            stats.shared += 1;
        }
    }
    if uses_v3 {
        stats.v3_best += 1;
        if crossed {
            stats.cross_tick += 1;
        }
        if boundary {
            stats.word_boundary += 1;
        }
    }
    if max_splits == 3 && best.legs[2].is_some() {
        stats.three += 1;
        if plan_shares(best, legs) {
            stats.three_shared += 1;
        }
        if uses_v3 {
            stats.three_v3 += 1;
            if crossed {
                stats.three_v3_cross += 1;
            }
            if plan_shared_v3(best, legs, pools) {
                stats.three_shared_v3 += 1;
            }
        }
    }
}

fn oracle(
    base: &SimGraph,
    legs: &[Leg],
    total: u128,
    exact_out: bool,
    max_splits: usize,
) -> (
    Option<Plan>,
    Option<Plan>,
    Option<Plan>,
    bool,
    bool,
    Vec<bool>,
) {
    let mut best = None;
    let mut single = None;
    let mut disjoint = None;
    let mut best_cross = false;
    let mut best_boundary = false;
    let mut path_feasible = vec![false; legs.len()];
    let mut arena = StateArena::new(base);
    let mut cache = QuoteCache::new();
    let shares = legs
        .iter()
        .map(|first| {
            legs.iter()
                .map(|second| shares_pool(*first, *second))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let better = |old: Option<Plan>, next: Plan| {
        old.is_none()
            || if exact_out {
                next.value < old.unwrap().value
            } else {
                next.value > old.unwrap().value
            }
    };
    for_each_allocation(legs.len(), total, max_splits, |allocation| {
        let mut state = arena.base;
        let mut value = 0u128;
        let mut feasible = true;
        let mut cross = false;
        let mut boundary = false;
        for &(index, amount) in allocation {
            let Some((n, c, b, _)) = apply_leg(
                &mut state,
                &mut arena,
                legs[index],
                amount,
                exact_out,
                &mut cache,
            ) else {
                feasible = false;
                break;
            };
            path_feasible[index] = true;
            if !exact_out && n == 0 {
                feasible = false;
                break;
            }
            value = value.saturating_add(n);
            cross |= c;
            boundary |= b;
        }
        if !feasible {
            return;
        }
        let mut slots = [None; 3];
        for (slot, &part) in allocation.iter().enumerate() {
            slots[slot] = Some(part);
        }
        let plan = Plan { value, legs: slots };
        if better(best, plan) {
            best = Some(plan);
            best_cross = cross;
            best_boundary = boundary;
        }
        if allocation.len() == 1 && better(single, plan) {
            single = Some(plan);
        }
        let shared = allocation.len() > 1
            && allocation.iter().enumerate().any(|(i, &(index, _))| {
                allocation[i + 1..]
                    .iter()
                    .any(|&(other, _)| shares[index][other])
            });
        if !shared && better(disjoint, plan) {
            disjoint = Some(plan);
        }
    });
    (
        best,
        single,
        disjoint,
        best_cross,
        best_boundary,
        path_feasible,
    )
}

fn complete_in(
    search: &xone_routing::SearchResult,
    legs: &[Leg],
    pools: &[Pool],
    feasible: &[bool],
) -> bool {
    legs.iter().zip(feasible).all(|(leg, &feasible)| {
        !feasible
            || search
                .candidates
                .iter()
                .any(|candidate| same_path(&candidate.edges, leg, pools))
    })
}

fn complete_out(
    search: &ExactOutSearchResult,
    legs: &[Leg],
    pools: &[Pool],
    feasible: &[bool],
) -> bool {
    legs.iter().zip(feasible).all(|(leg, &feasible)| {
        !feasible
            || search
                .candidates
                .iter()
                .any(|candidate| same_path(&candidate.edges, leg, pools))
    })
}

fn pool_from_template(id: usize, a: u8, b: u8, sim: &V3Sim, fee: u64, template: &Pool) -> Pool {
    let mut p = template.clone().into_data();
    p.pool_id = format!("0x{:040x}", id + 0x400);
    let (token0, token1) = if a <= b { (a, b) } else { (b, a) };
    p.token0 = format!("0x{:040x}", 0x100u16 + token0 as u16);
    p.token1 = format!("0x{:040x}", 0x100u16 + token1 as u16);
    p.reserve0 = Amount::zero();
    p.reserve1 = Amount::zero();
    p.fee_numerator = fee;
    p.fee_denominator = MILLION;
    p.v3 = Some(xone_domain::v3::V3State {
        implementation: String::new(),
        implementation_code_sha256: String::new(),
        factory_code_sha256: String::new(),
        fee_protocol: 0,
        sqrt_price_x96: Amount::checked(sim.sqrt.clone()).unwrap(),
        tick: sim.tick,
        liquidity: amount(sim.liquidity.clone().to_u128().unwrap()),
        tick_spacing: sim.spacing,
        factory: "0x0404040404040404040404040404040404040404".into(),
        code_sha256: "aa".repeat(32),
        max_steps: sim.max_steps,
        tick_words: sim
            .words
            .iter()
            .map(|(word_pos, bitmap)| V3BitmapWord {
                word_pos: *word_pos,
                bitmap: Amount::checked(bitmap.clone()).unwrap(),
            })
            .collect(),
        ticks: sim
            .ticks
            .iter()
            .map(|(tick, net)| V3Tick {
                tick: *tick,
                liquidity_gross: amount(net.unsigned_abs().max(1)),
                liquidity_net: net.to_string(),
            })
            .collect(),
        swap_fees: None,
        oracle: None,
    });
    Pool::from(p)
}

fn template() -> Pool {
    serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap()
}

fn sim_from_pool(pool: &Pool) -> V3Sim {
    let state = pool.v3.as_ref().unwrap();
    V3Sim {
        sqrt: state.sqrt_price_x96.0.clone(),
        tick: state.tick,
        liquidity: state.liquidity.0.clone(),
        spacing: state.tick_spacing,
        max_steps: state.max_steps,
        fee: pool.fee_numerator,
        words: Arc::new(
            state
                .tick_words
                .iter()
                .map(|w| (w.word_pos, w.bitmap.0.clone()))
                .collect(),
        ),
        ticks: Arc::new(
            state
                .ticks
                .iter()
                .map(|t| (t.tick, t.liquidity_net.parse().unwrap()))
                .collect(),
        ),
    }
}

fn make_v3(
    r: &mut Random,
    id: usize,
    a: u8,
    b: u8,
    template: &Pool,
    competitive: bool,
    overrides: V3Overrides,
) -> (Pool, V3Sim) {
    let config = r.range(0, (V3_CONFIGS.len() - 1) as u64) as usize;
    let spacing = overrides.spacing.unwrap_or_else(|| {
        overrides
            .fee
            .and_then(|fee| V3_CONFIGS.iter().find(|(_, candidate)| *candidate == fee))
            .map_or(V3_CONFIGS[config].0, |(spacing, _)| *spacing)
    });
    let fee = overrides.fee.unwrap_or_else(|| {
        overrides
            .spacing
            .and_then(|spacing| {
                V3_CONFIGS
                    .iter()
                    .find(|(candidate, _)| *candidate == spacing)
            })
            .map_or(V3_CONFIGS[config].1, |(_, fee)| *fee)
    });
    let span = if spacing == 1 { 8_000 } else { 40_000 };
    let current = overrides.current.unwrap_or_else(|| {
        let step = r.range(0, 10) as i32 - 5;
        (if step == -1 { -2 } else { step }) * spacing
    });
    let count = if overrides.single_position { 1 } else { 3 };
    let l1 = if competitive {
        if overrides.small_positions {
            4 + r.range(0, 5)
        } else if spacing == 1 {
            85 + r.range(0, 15)
        } else {
            40 + r.range(0, 20)
        }
    } else {
        180 + r.range(0, 40)
    };
    let left_near = current - spacing * r.range(1, 8) as i32;
    let right_near = current + spacing * r.range(1, 8) as i32;
    let right_far = right_near + spacing * r.range(8, 16) as i32;
    let wide = competitive || r.range(0, 99) < 85;
    let compressed_current = current.div_euclid(spacing);
    let word_start = compressed_current.div_euclid(256) * 256 * spacing;
    let positions = [
        (
            if overrides.single_position || overrides.small_positions {
                -span / 2
            } else {
                word_start
            },
            if wide {
                span / 2
            } else {
                current + spacing * 8
            },
            overrides.central_liquidity.unwrap_or_else(|| {
                if competitive {
                    if spacing == 1 {
                        110 + r.range(0, 20)
                    } else {
                        65 + r.range(0, 20)
                    }
                } else {
                    250 + r.range(0, 50)
                }
            }),
        ),
        (-span / 2, left_near, l1),
        (
            right_near,
            right_far.min(span / 2),
            if competitive {
                if overrides.small_positions {
                    4 + r.range(0, 5)
                } else if spacing == 1 {
                    70 + r.range(0, 15)
                } else {
                    35 + r.range(0, 20)
                }
            } else {
                180 + r.range(0, 40)
            },
        ),
    ];
    let mut net = BTreeMap::<i32, i128>::new();
    let mut gross = BTreeMap::<i32, u128>::new();
    for &(lo, hi, liq) in positions.iter().take(count as usize) {
        let lo = lo / spacing * spacing;
        let hi = hi / spacing * spacing;
        *net.entry(lo).or_default() += i128::from(liq);
        *net.entry(hi).or_default() -= i128::from(liq);
        *gross.entry(lo).or_default() += u128::from(liq);
        *gross.entry(hi).or_default() += u128::from(liq);
    }
    let active = net
        .iter()
        .filter(|(tick, _)| **tick <= current)
        .map(|(_, n)| *n)
        .sum::<i128>();
    // Keep a small state window with empty neighboring words so boundary-stop
    // behavior is exercised without making every quote walk a large bitmap.
    let words_min = net
        .keys()
        .map(|t| t.div_euclid(spacing).div_euclid(256))
        .min()
        .unwrap()
        .min(-2);
    let words_max = net
        .keys()
        .map(|t| t.div_euclid(spacing).div_euclid(256))
        .max()
        .unwrap()
        .max(2);
    let mut words = Vec::new();
    for pos in words_min..=words_max {
        let mut bitmap = BigUint::zero();
        for tick in net.keys().copied() {
            let compressed = tick.div_euclid(spacing);
            if compressed.div_euclid(256) == pos {
                bitmap |= BigUint::one() << compressed.rem_euclid(256) as usize;
            }
        }
        words.push((pos, bitmap));
    }
    let ticks = net
        .iter()
        .map(|(tick, net)| (*tick, *net))
        .collect::<Vec<_>>();
    let sim = V3Sim {
        sqrt: sqrt_ratio_at_tick(current),
        tick: current,
        liquidity: BigUint::from(active as u128),
        spacing,
        max_steps: 512,
        fee,
        words: Arc::new(words),
        ticks: Arc::new(ticks),
    };
    let mut p = pool_from_template(id, a, b, &sim, fee, template).into_data();
    p.v3.as_mut().unwrap().ticks = gross
        .iter()
        .map(|(tick, g)| V3Tick {
            tick: *tick,
            liquidity_gross: amount(*g),
            liquidity_net: net[tick].to_string(),
        })
        .collect();
    let p = Pool::from(p);
    (p, sim)
}

fn make_graph(seed: u64, v3_only: bool, three: bool) -> (SimGraph, Vec<Pool>, Vec<Leg>) {
    let template = template();
    let mut r = Random(seed);
    let draw = r.range(0, 9);
    let kind: u64 = if three {
        if draw <= 4 {
            0
        } else {
            if r.range(0, 1) == 0 {
                1
            } else {
                2
            }
        }
    } else {
        if draw <= 2 {
            0
        } else if draw <= 6 {
            1
        } else if draw <= 8 {
            2
        } else {
            3
        }
    };
    let (mut pairs, shared_pool) = if kind == 0 {
        (vec![(0, 1), (0, 1), (0, 1)], None)
    } else if kind == 1 && three {
        (vec![(0, 2), (2, 1), (2, 1), (2, 1)], Some(0))
    } else if kind == 1 {
        (vec![(0, 2), (2, 1), (2, 1)], Some(0))
    } else if kind == 2 && three {
        (vec![(0, 2), (0, 2), (0, 2), (2, 1)], Some(3))
    } else if kind == 2 {
        (vec![(0, 2), (2, 1), (0, 3), (3, 2)], Some(1))
    } else {
        (vec![(0, 1), (0, 2), (2, 1), (0, 3), (3, 1)], None)
    };
    for pair in &mut pairs {
        if r.range(0, 1) == 1 {
            *pair = (pair.1, pair.0);
        }
    }
    let all_v2_parallel = kind == 0 && !v3_only && r.range(0, 99) < if three { 30 } else { 5 };
    let all_v3_parallel =
        kind == 0 && !all_v2_parallel && r.range(0, 99) < if three { 60 } else { 95 };
    let force_v3_parallel = three && all_v2_parallel && seed.is_multiple_of(16);
    let mixed_shared_v2 = (kind == 1 || kind == 2) && !three && !v3_only && r.range(0, 99) < 70;
    let all_v2_shared =
        (kind == 1 || kind == 2) && !three && !v3_only && !mixed_shared_v2 && r.range(0, 99) < 5;
    let all_v3_shared = (kind == 1 || kind == 2) && !mixed_shared_v2 && !all_v2_shared;
    let mixed_parallel_v3 =
        (kind == 0 && !all_v2_parallel && !all_v3_parallel).then(|| r.range(0, 2) as usize);
    let shared_exit_liquidity = (all_v3_shared && kind == 1).then(|| {
        if three {
            40 + r.range(0, 20)
        } else {
            30 + r.range(0, 20)
        }
    });
    let mut use_v3 = pairs
        .iter()
        .enumerate()
        .map(|(i, _)| {
            if force_v3_parallel {
                i == (seed as usize % pairs.len())
            } else if mixed_shared_v2 {
                shared_pool != Some(i)
            } else if let Some(index) = mixed_parallel_v3 {
                i == index
            } else if three && all_v3_shared {
                shared_pool == Some(i)
            } else {
                (!all_v2_parallel && !all_v2_shared)
                    && (all_v3_parallel
                        || all_v3_shared
                        || v3_only
                        || shared_pool == Some(i) && r.range(0, 9) != 0
                        || r.range(0, 99) < 85)
            }
        })
        .collect::<Vec<_>>();
    if !all_v2_parallel && !all_v2_shared && !all_v3_shared && !use_v3.iter().any(|value| *value) {
        let index = r.range(0, (use_v3.len() - 1) as u64) as usize;
        use_v3[index] = true;
    }
    let parallel_center = if all_v2_parallel {
        24 + r.range(0, 12)
    } else {
        0
    };
    let parallel_spacing = if all_v3_parallel {
        Some(
            SPACINGS[if three {
                (2 + r.range(0, 1)) as usize
            } else {
                (1 + r.range(0, 2)) as usize
            }],
        )
    } else {
        None
    };
    let parallel_current = parallel_spacing.map(|spacing| {
        if three {
            let draw = r.range(0, 9);
            let offset = if draw == 0 {
                -1
            } else if draw == 1 {
                1
            } else {
                0
            };
            offset * spacing
        } else {
            let step = r.range(0, 10) as i32 - 5;
            (if step == -1 { -2 } else { step }) * spacing
        }
    });
    let parallel_liquidity = all_v3_parallel.then(|| {
        if three {
            12 + r.range(0, 12)
        } else {
            20 + r.range(0, 10)
        }
    });
    let shared_spacing =
        (all_v3_shared || mixed_shared_v2).then(|| SPACINGS[(1 + r.range(0, 2)) as usize]);
    let shared_current = shared_spacing.map(|spacing| {
        let offset = r.range(0, 2) as i32 - 1;
        offset * spacing
    });
    let mut pools = Vec::new();
    let mut sims = Vec::new();
    for (i, &(a, b)) in pairs.iter().enumerate() {
        if !use_v3[i] {
            let (low, high) = if mixed_shared_v2 && shared_pool == Some(i) {
                (5_000, 7_000)
            } else if kind == 0 {
                (25, 55)
            } else if all_v2_shared && shared_pool == Some(i) {
                (80, 130)
            } else if three && all_v3_shared && shared_pool != Some(i) {
                (25, 40)
            } else if all_v2_shared {
                (45, 80)
            } else if three && shared_pool == Some(i) {
                (35, 50)
            } else if three {
                (50, 100)
            } else if shared_pool == Some(i) {
                (100, 180)
            } else if i + 1 == pairs.len() {
                (30, 70)
            } else {
                (60, 140)
            };
            let (ra, rb) = if kind == 0 {
                let center = if all_v2_parallel {
                    parallel_center
                } else {
                    low + r.range(0, high - low)
                };
                (
                    center.saturating_sub(r.range(0, 1)),
                    center.saturating_add(r.range(0, 1)),
                )
            } else {
                let reserve = low + r.range(0, high - low);
                (reserve, reserve)
            };
            let p = super::pool(i + 100, a, b, ra, rb);
            pools.push(p);
            sims.push(SimPool::V2 {
                ra: ra as u128,
                rb: rb as u128,
            });
        } else {
            let central_override = if force_v3_parallel {
                Some(120 + r.range(0, 20))
            } else if mixed_parallel_v3 == Some(i) {
                Some(40 + r.range(0, 20))
            } else if mixed_shared_v2 {
                Some(10 + r.range(0, 5))
            } else if all_v3_shared {
                if kind == 1 {
                    if shared_pool == Some(i) {
                        Some(if three {
                            30 + r.range(0, 10)
                        } else {
                            500 + r.range(0, 80)
                        })
                    } else if !three {
                        Some(shared_exit_liquidity.unwrap())
                    } else {
                        None
                    }
                } else if kind == 2 {
                    if shared_pool == Some(i) {
                        Some(if three {
                            30 + r.range(0, 10)
                        } else {
                            180 + r.range(0, 50)
                        })
                    } else if !three && (i == 2 || i == 3) {
                        Some(150 + r.range(0, 40))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };
            let keep_parallel_shape = kind == 0 && (!three || r.range(0, 99) < 55);
            let fee_for_pool = if kind == 0 && keep_parallel_shape && all_v3_parallel {
                Some(if three {
                    if (seed + i as u64).is_multiple_of(100) {
                        500
                    } else {
                        100
                    }
                } else {
                    FEES[r.range(0, (FEES.len() - 1) as u64) as usize]
                })
            } else if kind == 0 {
                None
            } else if all_v3_shared || mixed_shared_v2 {
                Some(if three {
                    if (seed + i as u64).is_multiple_of(100) {
                        500
                    } else {
                        100
                    }
                } else {
                    FEES[r.range(0, (FEES.len() - 1) as u64) as usize]
                })
            } else {
                None
            };
            let central_liquidity = if kind == 0 {
                if force_v3_parallel {
                    central_override
                } else if three {
                    Some(parallel_liquidity.unwrap_or_else(|| 25 + r.range(0, 10)) + r.range(0, 8))
                } else {
                    parallel_liquidity.map(|base| base + r.range(0, 10))
                }
            } else if all_v3_shared || mixed_shared_v2 {
                central_override
            } else {
                None
            };
            let current = if kind == 0 && keep_parallel_shape {
                parallel_current
                    .zip(parallel_spacing)
                    .map(|(current, spacing)| current + (r.range(0, 2) as i32 - 1) * spacing)
            } else if all_v3_shared || mixed_shared_v2 {
                shared_current
                    .zip(shared_spacing)
                    .map(|(current, spacing)| current + (r.range(0, 2) as i32 - 1) * spacing)
            } else {
                None
            };
            let single_position = three && all_v3_parallel && seed.is_multiple_of(2);
            let (p, sim) = make_v3(
                &mut r,
                i + seed as usize,
                a,
                b,
                &template,
                three || all_v3_parallel || all_v3_shared || mixed_shared_v2,
                V3Overrides {
                    fee: fee_for_pool,
                    single_position,
                    small_positions: three && !single_position,
                    spacing: if kind == 0 && keep_parallel_shape {
                        parallel_spacing
                    } else if all_v3_shared || mixed_shared_v2 {
                        shared_spacing
                    } else {
                        None
                    },
                    current,
                    central_liquidity,
                },
            );
            pools.push(p);
            sims.push(SimPool::V3 {
                sim,
                zero_for_one: a <= b,
            });
        }
    }
    let legs = enumerate_pairs(&pairs);
    (SimGraph { pairs, pools: sims }, pools, legs)
}

fn search_budget(total: u128) -> Budget {
    Budget {
        split_parts: total.min(2) as usize,
        max_hops: 3,
        max_candidates: 64,
        max_expansions: 1_000,
    }
}

fn limits(total: u128, max_splits: usize) -> OptimizationLimits {
    OptimizationLimits {
        parts: total as usize,
        max_splits,
        max_evaluations: 10_000,
    }
}

fn weighted_small_amount(random: &mut Random, base: u128) -> u128 {
    base + random.range(0, 3) as u128
}

fn check_one(seed: u64, max_splits: usize, stats_in: &mut Stats, stats_out: &mut Stats) {
    // Three-leg totals stay in the price-impact range while keeping the full
    // ordered P(paths, 3) * C(total - 1, 2) grid under the default test budget.
    let v3_only = if max_splits == 3 {
        seed.is_multiple_of(8)
    } else {
        seed.is_multiple_of(2)
    };
    let (sim, pools, legs) = make_graph(seed, v3_only, max_splits == 3);
    let mut amounts = Random(seed ^ 0x9e37_79b9_7f4a_7c15);
    let input = if max_splits == 2 {
        amounts.range(25, 28) as u128
    } else {
        weighted_small_amount(&mut amounts, 21)
    };
    let target = if max_splits == 2 {
        match seed % 16 {
            0 => 15,
            1 => 14,
            2 => 13,
            _ => 12,
        }
    } else {
        weighted_small_amount(&mut amounts, 7)
    };
    let graph = Graph::build(&pools).unwrap();
    let fresh_in = stats_in.begin(graph_signature(&sim, input, false, max_splits), input);
    let run_in = || {
        let oracle = oracle(&sim, &legs, input, false, max_splits);
        let search = xone_routing::search(
            &graph,
            &pools,
            SELL,
            BUY,
            &amount(input),
            search_budget(input),
        )
        .unwrap();
        let result = optimize_with_limits(
            &pools,
            &search.candidates,
            &amount(input),
            &Amount::zero(),
            limits(input, max_splits),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
        );
        (oracle, search, result)
    };
    let (oracle_in, search_in, result_in) = run_in();
    let context = format!(
        "seed={seed} input={input} pools={:?} oracle={:?}",
        sim.pairs,
        oracle_in.0.map(|p| (p.value, p.legs))
    );
    match (oracle_in.0, result_in) {
        (None, Err(_)) => {
            stats_in.outcome(Outcome::Infeasible, fresh_in);
        }
        (None, Ok(found)) => {
            assert_eq!(units(&found.allocation.gross_buy_amount), 0, "{context}");
            stats_in.outcome(Outcome::Infeasible, fresh_in);
        }
        (Some(_best), Err(error)) => {
            assert!(
                search_in.budget_exhausted
                    || search_in.search_work_limit_hit
                    || !complete_in(&search_in, &legs, &pools, &oracle_in.5),
                "{context} undisclosed {error:?}"
            );
            stats_in.outcome(Outcome::Undisclosed, fresh_in);
        }
        (Some(best), Ok(found)) => {
            let allocation = &found.allocation;
            let context = format!("{context} production={:?}", allocation.routes);
            let mut arena = StateArena::new(&sim);
            let mut state = arena.base;
            let mut cache = QuoteCache::new();
            let mut received = 0;
            let mut cross = false;
            let mut boundary = false;
            for (index, route) in allocation.routes.iter().enumerate() {
                let leg = leg_of(&route.path.edges, &legs, &pools);
                let (out, c, b, trace) = apply_leg(
                    &mut state,
                    &mut arena,
                    leg,
                    units(&route.amount_in),
                    false,
                    &mut cache,
                )
                .unwrap();
                cross |= c;
                boundary |= b;
                received += out;
                if allocation.routes.len() > 1 || !allocation.route_amounts.is_empty() {
                    assert_trace_values(
                        &allocation.route_amounts[index].amounts,
                        &trace[..=leg.len as usize],
                        &context,
                    );
                }
                assert_eq!(units(&route.amount_out), out, "{context} trace={trace:?}");
                assert_eq!(units(&route.amount_in), trace[0], "{context}");
            }
            assert_eq!(received, units(&allocation.gross_buy_amount), "{context}");
            let exhaustive = found.grid_exhaustive && !found.budget_exhausted;
            if exhaustive && complete_in(&search_in, &legs, &pools, &oracle_in.5) {
                assert_eq!(received, best.value, "{context}");
                stats_in.outcome(Outcome::Strict, fresh_in);
                record_strict(StrictRecord {
                    stats: stats_in,
                    fresh: fresh_in,
                    best,
                    legs: &legs,
                    pools: &sim.pools,
                    max_splits,
                    shared: oracle_in.2.map(|p| p.value) != Some(best.value),
                    crossed: cross,
                    boundary,
                });
            } else {
                stats_in.outcome(Outcome::Undisclosed, fresh_in);
                assert!(
                    received == best.value || !complete_in(&search_in, &legs, &pools, &oracle_in.5),
                    "{context}"
                );
            }
        }
    }
    let fresh_out = stats_out.begin(graph_signature(&sim, target, true, max_splits), target);
    let run_out = || {
        let oracle = oracle(&sim, &legs, target, true, max_splits);
        let search = xone_routing::exact_out::search(
            &graph,
            &pools,
            SELL,
            BUY,
            &amount(target),
            search_budget(target),
            SearchExecution {
                max_pools_per_hop: None,
                control: None,
                funds: None,
            },
        )
        .unwrap();
        let result = optimize_with_costs(
            &pools,
            &search.candidates,
            &amount(target),
            &amount(u64::MAX.into()),
            limits(target, max_splits),
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            &mut |_: &ExactOutAllocation| Ok(Some(Amount::zero())),
        );
        (oracle, search, result)
    };
    let (oracle_out, search_out, result_out) = run_out();
    let context = format!(
        "seed={seed} target={target} pools={:?} oracle={:?}",
        sim.pairs,
        oracle_out.0.map(|p| (p.value, p.legs))
    );
    match (oracle_out.0, result_out) {
        (None, Err(_)) => {
            stats_out.outcome(Outcome::Infeasible, fresh_out);
        }
        (None, Ok(_)) => panic!("{context} production found an infeasible plan"),
        (Some(_best), Err(error)) => {
            assert!(
                search_out.budget_exhausted
                    || search_out.search_work_limit_hit
                    || !complete_out(&search_out, &legs, &pools, &oracle_out.5),
                "{context} undisclosed {error:?}"
            );
            stats_out.outcome(Outcome::Undisclosed, fresh_out);
        }
        (Some(best), Ok(found)) => {
            let found = found.optimization;
            let allocation = &found.allocation;
            let context = format!("{context} production={:?}", allocation.routes);
            let mut arena = StateArena::new(&sim);
            let mut state = arena.base;
            let mut cache = QuoteCache::new();
            let mut paid = 0;
            let mut cross = false;
            let mut boundary = false;
            for route in &allocation.routes {
                let leg = leg_of(&route.edges, &legs, &pools);
                let output = units(route.output_target());
                let (input, c, b, trace) =
                    apply_leg(&mut state, &mut arena, leg, output, true, &mut cache).unwrap();
                paid += input;
                cross |= c;
                boundary |= b;
                assert_trace_values(&route.amounts, &trace[..=leg.len as usize], &context);
                assert_eq!(trace[leg.len as usize], output, "{context}");
            }
            assert_eq!(paid, units(&allocation.required_input), "{context}");
            let exhaustive = found.grid_exhaustive && !found.budget_exhausted;
            if exhaustive && complete_out(&search_out, &legs, &pools, &oracle_out.5) {
                assert_eq!(paid, best.value, "{context}");
                stats_out.outcome(Outcome::Strict, fresh_out);
                record_strict(StrictRecord {
                    stats: stats_out,
                    fresh: fresh_out,
                    best,
                    legs: &legs,
                    pools: &sim.pools,
                    max_splits,
                    shared: oracle_out.2.map(|p| p.value) != Some(best.value),
                    crossed: cross,
                    boundary,
                });
            } else {
                stats_out.outcome(Outcome::Undisclosed, fresh_out);
                assert!(
                    paid == best.value || !complete_out(&search_out, &legs, &pools, &oracle_out.5),
                    "{context}"
                );
            }
        }
    }
}

fn run_shard(shard: usize, three: bool) {
    let graphs = environment(
        if three {
            "XONE_RANDOM_V3_THREE_SEEDS"
        } else {
            "XONE_RANDOM_V3_SEEDS"
        },
        default_graphs(three),
    );
    let start = environment("XONE_RANDOM_GRAPH_START", 0);
    let shards = 16;
    let mut sold = Stats::default();
    let mut bought = Stats::default();
    for seed in start + shard * graphs / shards..start + (shard + 1) * graphs / shards {
        check_one(
            seed as u64 + if three { 100_000 } else { 0 },
            if three { 3 } else { 2 },
            &mut sold,
            &mut bought,
        );
    }
    assert_eq!(sold.outcomes.iter().sum::<usize>(), sold.total);
    assert_eq!(bought.outcomes.iter().sum::<usize>(), bought.total);
    println!("v3 shard={shard} three={three} exact_in={sold:?} exact_out={bought:?}");
    record_summary(three, &sold, &bought);
    if graphs == default_graphs(three) && start == 0 {
        if three {
            assert!(
                sold.strict >= 10 && bought.strict >= 10,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
        } else {
            assert!(
                sold.strict >= 20 && bought.strict >= 20,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
            assert!(
                sold.split >= 5 && bought.split >= 5,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
            assert!(
                sold.shared >= 1 && bought.shared >= 1,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
            assert!(
                sold.cross_tick >= 6 && bought.cross_tick >= 4,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
            assert!(
                sold.word_boundary >= 1 && bought.word_boundary >= 1,
                "shard={shard} sold={sold:?} bought={bought:?}"
            );
        }
    }
}

#[test]
fn v3_tick_factor_known_values() {
    assert_eq!(sqrt_ratio_at_tick(0), BigUint::from(1u32) << 96usize);
    assert_eq!(sqrt_ratio_at_tick(MIN_TICK).to_string(), "4295128739");
    assert_eq!(
        sqrt_ratio_at_tick(MAX_TICK).to_string(),
        "1461446703485210103287273052203988822378723970342"
    );
}

#[test]
fn v3_independent_fixture_vectors_match_recordings() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-quotes.json")).unwrap();
    let cases = file["cases"].as_array().unwrap();
    // Take every second row across the complete file so all pool and fee bands
    // participate. Two synthetic rows exceed the oracle's u128 output range.
    let sample_indices = cases
        .iter()
        .enumerate()
        .filter(|(index, _)| index % 2 == 0)
        .map(|(index, _)| index)
        .collect::<std::collections::BTreeSet<_>>();
    let mut checked = 0;
    let mut errors = 0;
    let mut sampled = 0;
    let mut unsupported = 0;
    let mut directions = std::collections::BTreeSet::new();
    let mut fees = std::collections::BTreeSet::new();
    let mut fee_counts = BTreeMap::<u64, usize>::new();
    let mut crossed = 0;
    let mut boundaries = 0;
    for (index, case) in cases.iter().enumerate() {
        if !sample_indices.contains(&index) {
            continue;
        }
        sampled += 1;
        directions.insert(case["zero_for_one"].as_bool().unwrap());
        let fee = case["pool"]["fee_numerator"].as_u64().unwrap();
        fees.insert(fee);
        *fee_counts.entry(fee).or_default() += 1;
        if case["expected"]["error"].is_string() {
            let p: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
            let sim = sim_from_pool(&p);
            assert!(
                quote_v3(
                    &sim,
                    case["input"].as_str().unwrap().parse().unwrap(),
                    case["zero_for_one"].as_bool().unwrap(),
                    false,
                )
                .is_none(),
                "{} expected an independent error",
                case["name"]
            );
            errors += 1;
            continue;
        }
        if case["expected"]["amount_out"]
            .as_str()
            .and_then(|value| value.parse::<u128>().ok())
            .is_none()
        {
            unsupported += 1;
            continue;
        }
        let p: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let sim = sim_from_pool(&p);
        let quoted = quote_v3(
            &sim,
            case["input"].as_str().unwrap().parse().unwrap(),
            case["zero_for_one"].as_bool().unwrap(),
            false,
        );
        let (out, _, did_cross, did_boundary) =
            quoted.unwrap_or_else(|| panic!("{} independent quote was infeasible", case["name"]));
        assert_eq!(
            out.to_string(),
            case["expected"]["amount_out"].as_str().unwrap(),
            "{}",
            case["name"]
        );
        crossed += usize::from(did_cross);
        boundaries += usize::from(did_boundary);
        checked += 1;
    }
    println!("SDK vectors corpus={} sampled={} successful={} errors={} unsupported={} directions={} fees={} fee_counts={fee_counts:?} crossed={} word_boundaries={}", cases.len(), sampled, checked, errors, unsupported, directions.len(), fees.len(), crossed, boundaries);
    assert_eq!(checked + errors + unsupported, sampled);
    assert_eq!(directions.len(), 2);
    assert_eq!(fees.len(), 5);
    assert!(fee_counts.values().all(|count| *count > 0));
    assert!(crossed >= 20);
    assert!(boundaries >= 20);
}

#[test]
fn v3_independent_exact_out_fixture_grid_matches_recordings() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-exact-out.json")).unwrap();
    let mut checked = 0;
    for grid in file["grids"].as_array().unwrap() {
        for row in grid["grid"].as_array().unwrap() {
            for quote in row["rows"].as_array().unwrap() {
                let pool: Pool = serde_json::from_value(quote["pool"].clone()).unwrap();
                let sim = sim_from_pool(&pool);
                let target = quote["target"].as_str().unwrap().parse().unwrap();
                let zero = quote["zeroForOne"].as_bool().unwrap();
                let (input, _, _, _) = quote_v3(&sim, target, zero, true).unwrap();
                assert_eq!(
                    input.to_string(),
                    quote["requiredInput"].as_str().unwrap(),
                    "{}",
                    quote["name"]
                );
                checked += 1;
            }
        }
    }
    assert!(checked >= 10);
}

#[test]
fn random_v3_graphs_match_oracle_0() {
    run_shard(0, false);
}
#[test]
fn random_v3_graphs_match_oracle_1() {
    run_shard(1, false);
}
#[test]
fn random_v3_graphs_match_oracle_2() {
    run_shard(2, false);
}
#[test]
fn random_v3_graphs_match_oracle_3() {
    run_shard(3, false);
}
#[test]
fn random_v3_graphs_match_oracle_4() {
    run_shard(4, false);
}
#[test]
fn random_v3_graphs_match_oracle_5() {
    run_shard(5, false);
}
#[test]
fn random_v3_graphs_match_oracle_6() {
    run_shard(6, false);
}
#[test]
fn random_v3_graphs_match_oracle_7() {
    run_shard(7, false);
}
#[test]
fn random_v3_graphs_match_oracle_8() {
    run_shard(8, false);
}
#[test]
fn random_v3_graphs_match_oracle_9() {
    run_shard(9, false);
}
#[test]
fn random_v3_graphs_match_oracle_10() {
    run_shard(10, false);
}
#[test]
fn random_v3_graphs_match_oracle_11() {
    run_shard(11, false);
}
#[test]
fn random_v3_graphs_match_oracle_12() {
    run_shard(12, false);
}
#[test]
fn random_v3_graphs_match_oracle_13() {
    run_shard(13, false);
}
#[test]
fn random_v3_graphs_match_oracle_14() {
    run_shard(14, false);
}
#[test]
fn random_v3_graphs_match_oracle_15() {
    run_shard(15, false);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_0() {
    run_shard(0, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_1() {
    run_shard(1, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_2() {
    run_shard(2, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_3() {
    run_shard(3, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_4() {
    run_shard(4, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_5() {
    run_shard(5, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_6() {
    run_shard(6, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_7() {
    run_shard(7, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_8() {
    run_shard(8, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_9() {
    run_shard(9, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_10() {
    run_shard(10, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_11() {
    run_shard(11, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_12() {
    run_shard(12, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_13() {
    run_shard(13, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_14() {
    run_shard(14, true);
}
#[test]
fn random_v3_three_leg_graphs_match_oracle_15() {
    run_shard(15, true);
}
