//! Deterministic workloads and an independent simple-path oracle.
#[path = "../../../routing/tests/support/recall.rs"]
mod recall;

use num_traits::ToPrimitive;
use recall::{make_graph, next, pool, P};
use std::collections::BTreeMap;
use xone_domain::{v2_swap, Amount, Pool};
use xone_routing::Graph;

pub const SELL: &str = "0x0000000000000000000000000000000000000001";
pub const BUY: &str = "0x0000000000000000000000000000000000000004";

pub fn amount(value: u128) -> Amount {
    Amount::checked(value.into()).unwrap()
}

pub(super) fn pair(id: usize, a: usize, b: usize, ra: u128, rb: u128) -> Pool {
    let (a, b, ra, rb) = if a < b {
        (a, b, ra, rb)
    } else {
        (b, a, rb, ra)
    };
    pool(id, P { a, b, ra, rb })
}

// A direct order competes with two- and three-hop alternatives. Fanout is
// distinct assets, not repeated copies of an edge or disconnected filler.
pub fn hubs(mut seed: u64, count: usize, leaves: usize) -> Vec<Pool> {
    let mut pools = Vec::new();
    let depth = 100_000_000;
    let bridge = if seed.is_multiple_of(2) { 108 } else { 96 };
    if !seed.is_multiple_of(3) {
        pools.push(pair(0, 0, 3, depth, depth * 95 / 100));
    }
    for i in 0..count {
        let hub = 4 + i;
        let rate = 10_000 + u128::from(next(&mut seed) % 250);
        pools.push(pair(pools.len(), 0, hub, depth, depth * rate / 10_000));
        for j in 0..leaves {
            let leaf = count + 4 + i * leaves + j;
            let x = 1_000_000 + u128::from(next(&mut seed));
            pools.push(pair(pools.len(), hub, leaf, x, x));
        }
        let rate = 10_000 + u128::from(next(&mut seed) % 250);
        pools.push(pair(pools.len(), hub, 3, depth, depth * rate / 10_000));
    }
    pools.push(pair(pools.len(), 4, 3 + count, depth, depth * bridge / 100));
    pools
}

fn parallel(mut seed: u64) -> Vec<Pool> {
    let mut pools = Vec::new();
    let n = 300 + (next(&mut seed) % 151) as usize;
    for (a, b, count) in [(0, 3, 4), (0, 1, n), (1, 3, n)] {
        for _ in 0..count {
            let depth = 1_000_000 + u128::from(next(&mut seed) % 9_000_000);
            let rate = 9_700 + u128::from(next(&mut seed) % 601);
            pools.push(pair(pools.len(), a, b, depth, depth * rate / 10_000));
        }
    }
    pools
}

fn mixed(mut seed: u64) -> Vec<Pool> {
    let mut pools = Vec::new();
    for i in 0..36 {
        let depth = 1_000_000 + u128::from(next(&mut seed) % 5_000_000);
        let rate = 9_900 + u128::from(next(&mut seed) % 201);
        pools.push(pair(i, 0, 3, depth, depth * rate / 10_000));
    }
    let v3: Pool =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-state.json")).unwrap();
    let stable: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/stable-allocations.json"
    ))
    .unwrap();
    let curve: Pool = serde_json::from_value(
        stable["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| case["pool"]["protocol"] == "curve-plain2-basic")
            .unwrap()["pool"]
            .clone(),
    )
    .unwrap();
    for mut p in [v3, curve] {
        p.pool_id = format!("0x{:040x}", 1000 + pools.len());
        p.token0 = SELL.into();
        p.token1 = BUY.into();
        pools.push(p);
    }
    pools
}

fn capacity(seed: usize) -> Vec<Pool> {
    // Each input balance has room for just over half of the requested
    // amount before the uint112 bound, for both buy and sell orders.
    let max = (1u128 << 112) - 1;
    (0..2)
        .map(|i| pair(i, 0, 3, max - 12 - (seed + i) as u128, max))
        .collect()
}

struct Arc<'a> {
    pool: &'a Pool,
    to: &'a str,
    zero_for_one: bool,
    x: u128,
    y: u128,
}

impl Arc<'_> {
    fn price(&self, value: u128, reverse: bool) -> Option<u128> {
        // Local integer formulas for equal-balance V2 pairs. The other
        // protocols use only the corresponding single-pool math kernels.
        if self.pool.protocol != v2_swap::PROFILE {
            return if reverse {
                xone_protocol_math::quote_exact_out(self.pool, &amount(value), self.zero_for_one)
                    .unwrap()
                    .amount_in
                    .0
                    .to_u128()
            } else {
                xone_protocol_math::quote_exact_in(self.pool, &amount(value), self.zero_for_one)
                    .unwrap()
                    .amount_out
                    .0
                    .to_u128()
            };
        }
        let (x, y) = (self.x, self.y);
        let (input, output) = if reverse {
            if value >= y {
                return None;
            }
            (x * value * 1000 / ((y - value) * 997) + 1, value)
        } else {
            (value, y * value * 997 / (x * 1000 + value * 997))
        };
        (input + x < (1u128 << 112) && output > 0).then_some(if reverse { input } else { output })
    }
}

struct Oracle<'a> {
    next: BTreeMap<&'a str, Vec<Arc<'a>>>,
    target: &'static str,
    reverse: bool,
}

impl<'a> Oracle<'a> {
    fn new(pools: &'a [Pool], reverse: bool) -> Self {
        let mut next = BTreeMap::<&str, Vec<Arc<'_>>>::new();
        for pool in pools {
            let (a, b) = (pool.token0.as_str(), pool.token1.as_str());
            let (x, y) = (
                pool.reserve0.0.to_u128().unwrap(),
                pool.reserve1.0.to_u128().unwrap(),
            );
            for (from, to, zero_for_one, x, y) in [(a, b, true, x, y), (b, a, false, y, x)] {
                let (from, to) = if reverse { (to, from) } else { (from, to) };
                next.entry(from).or_default().push(Arc {
                    pool,
                    to,
                    zero_for_one,
                    x,
                    y,
                });
            }
        }
        Self {
            next,
            target: if reverse { SELL } else { BUY },
            reverse,
        }
    }

    // Enumerate each pool choice even within a parallel pair. Every pool in
    // these fixtures is binary, so a repeated pool would repeat a token.
    fn best(&self, seen: &mut Vec<&'a str>, value: u128) -> Option<u128> {
        let at = *seen.last().unwrap();
        if at == self.target {
            return Some(value);
        }
        if seen.len() > 3 {
            return None;
        }
        let mut best = None;
        for arc in &self.next[at] {
            if seen.contains(&arc.to) {
                continue;
            }
            if let Some(next) = arc.price(value, self.reverse) {
                seen.push(arc.to);
                if let Some(v) = self.best(seen, next) {
                    if best.is_none_or(|old| if self.reverse { v < old } else { v > old }) {
                        best = Some(v);
                    }
                }
                seen.pop();
            }
        }
        best
    }
}

pub fn cases(
    full: bool,
    visit: impl FnMut(&'static str, usize, &[Pool], &Graph, &Amount, bool, Option<u128>),
) {
    shard(full, 0, 1, visit);
}

pub fn shard(
    full: bool,
    worker: usize,
    workers: usize,
    mut visit: impl FnMut(&'static str, usize, &[Pool], &Graph, &Amount, bool, Option<u128>),
) {
    let mut run = |name: &'static str, index: usize, pools: Vec<Pool>, orders: &[u128]| {
        let graph = Graph::build(&pools).unwrap();
        for reverse in [false, true] {
            let oracle = Oracle::new(&pools, reverse);
            for &q in orders {
                let best = oracle.best(&mut vec![if reverse { BUY } else { SELL }], q);
                visit(name, index, &pools, &graph, &amount(q), reverse, best);
            }
        }
    };
    let seed = 0x9e37_79b9_7f4a_7c15;
    let indices = |count| (worker..if full { count } else { 1 }).step_by(workers);
    for i in indices(24) {
        let sizes = [100, 100_000, 1_000_000];
        run(
            "parallel",
            i,
            parallel(seed + i as u64),
            if full { &sizes } else { &sizes[2..] },
        );
    }
    for i in indices(12) {
        let n = 2 + i % 3;
        let depth = [300, 600, 900, 1200][i / 3];
        run("hubs", i, hubs(seed + i as u64, n, depth), &[10_000]);
    }
    for i in indices(8) {
        run(
            "mixed",
            i,
            mixed(seed + i as u64),
            if full {
                &[100, 1000, 10_000]
            } else {
                &[10_000]
            },
        );
        run("capacity", i, capacity(i), &[20 + i as u128 * 2]);
    }
    // Same seeds, density, amounts and bucket sizes as candidate_recall_full_statistics.
    for (bucket, (name, size)) in [("g4", 4), ("g8", 8), ("g16", 16), ("g32", 32)]
        .into_iter()
        .enumerate()
    {
        for i in indices(75) {
            let ordinal = bucket * 75 + i;
            let model = make_graph(
                seed.wrapping_add(ordinal as u64 * 0x9e37),
                8 + ordinal % 5,
                size,
                true,
            );
            assert_eq!(model.max_group, size);
            let base = model.pools.iter().map(|p| p.ra.min(p.rb)).min().unwrap() / 1000;
            let rows = model
                .pools
                .into_iter()
                .enumerate()
                .map(|(id, p)| pool(id, p))
                .collect();
            let sizes = [base.max(1), (base * 10).max(1), (base * 100).max(1)];
            run(name, i, rows, if full { &sizes } else { &sizes[2..] });
        }
    }
}
