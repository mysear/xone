//! Exhaustive integer oracle for small random V2 graphs. Its arithmetic, path
//! enumeration and pool state are local to this file, so it shares no code with
//! the routing and optimizer crates it checks.
use std::sync::OnceLock;
use xone_domain::{protocols::V2State, v2_swap::V2SwapState, Amount, Pool, Snapshot};
use xone_optimizer::{
    exact_out::{optimize_with_costs, ExactOutAllocation},
    optimize_with_limits, OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Edge, Graph, SearchExecution};

#[path = "random_graph_oracle/v3.rs"]
mod random_graph_oracle_v3;

const MAX_POOLS: usize = 6;
const SELL: &str = "0x0000000000000000000000000000000000000100";
const BUY: &str = "0x0000000000000000000000000000000000000101";
const DEFAULT_GRAPHS: usize = 2_000;
const SHARDS: usize = 8;
const MIN_STRICT: usize = 110;
const MIN_SPLIT: usize = 45;
const MIN_SHARED: usize = 20;

#[derive(Clone, Copy, Debug)]
struct SimPool {
    a: u8,
    b: u8,
    ra: u64,
    rb: u64,
}

/// Pool indices and directions from the sell token to the buy token.
#[derive(Clone, Copy, Debug)]
struct Leg {
    hops: [(u8, bool); 3],
    len: u8,
}

/// Best value with the ordered (path index, amount) legs that reach it.
#[derive(Clone, Copy, Debug)]
struct Plan {
    value: u128,
    legs: [Option<(usize, u128)>; 2],
}

#[derive(Clone, Copy, Debug)]
struct SimGraph {
    pools: [SimPool; MAX_POOLS],
    len: usize,
}

/// Node amounts along one leg. Only the first `len + 1` entries are used.
type Trace = [u128; 4];

#[derive(Default, Debug)]
struct Stats {
    strict: usize,
    split: usize,
    shared: usize,
    infeasible: usize,
}

impl SimGraph {
    fn add(&mut self, a: u8, b: u8, ra: u64, rb: u64) {
        self.pools[self.len] = SimPool { a, b, ra, rb };
        self.len += 1;
    }

    fn reserves(&self, (index, forward): (u8, bool)) -> (u128, u128) {
        let p = self.pools[index as usize];
        if forward {
            (p.ra.into(), p.rb.into())
        } else {
            (p.rb.into(), p.ra.into())
        }
    }

    fn swap(&mut self, (index, forward): (u8, bool), paid: u128, received: u128) {
        let p = &mut self.pools[index as usize];
        let (into, from) = if forward {
            (&mut p.ra, &mut p.rb)
        } else {
            (&mut p.rb, &mut p.ra)
        };
        *into += u64::try_from(paid).unwrap();
        *from -= u64::try_from(received).unwrap();
    }

    /// Plain (token, token, reserve, reserve) rows for failure messages.
    fn rows(&self) -> Vec<(u8, u8, u64, u64)> {
        let pools = &self.pools[..self.len];
        pools.iter().map(|p| (p.a, p.b, p.ra, p.rb)).collect()
    }
}

fn amount(v: u128) -> Amount {
    Amount::checked(v.into()).unwrap()
}

fn units(a: &Amount) -> u128 {
    a.to_string().parse().unwrap()
}

fn amount_out(x: u128, y: u128, input: u128) -> u128 {
    y * input * 997 / (x * 1000 + input * 997)
}

/// UniswapV2Library.getAmountIn: floor plus one, also when the division is exact.
fn amount_in(x: u128, y: u128, output: u128) -> Option<u128> {
    (output < y).then(|| x * output * 1000 / ((y - output) * 997) + 1)
}

fn apply_in(state: &mut SimGraph, leg: Leg, input: u128) -> Trace {
    let mut trace = [input; 4];
    for (k, &hop) in leg.hops[..leg.len as usize].iter().enumerate() {
        let (x, y) = state.reserves(hop);
        trace[k + 1] = amount_out(x, y, trace[k]);
        state.swap(hop, trace[k], trace[k + 1]);
    }
    trace
}

fn apply_out(state: &mut SimGraph, leg: Leg, output: u128) -> Option<Trace> {
    let mut trace = [output; 4];
    for (k, &hop) in leg.hops[..leg.len as usize].iter().enumerate().rev() {
        let (x, y) = state.reserves(hop);
        trace[k] = amount_in(x, y, trace[k + 1])?;
        state.swap(hop, trace[k], trace[k + 1]);
    }
    Some(trace)
}

/// Paths of at most three hops. Like `tokens.contains` and the pool check in
/// routing/src/lib.rs and exact_out.rs, no token or pool may repeat.
fn enumerate(g: SimGraph) -> Vec<Leg> {
    let pairs = g.pools[..g.len]
        .iter()
        .map(|p| (p.a, p.b))
        .collect::<Vec<_>>();
    enumerate_pairs(&pairs)
}

/// Shared routing path enumeration for all oracle pool models.
/// The production graph forbids repeated tokens and pools and caps paths at
/// three hops (`routing/src/lib.rs` and `routing/src/exact_out.rs`).
fn enumerate_pairs(pairs: &[(u8, u8)]) -> Vec<Leg> {
    fn rec(
        pairs: &[(u8, u8)],
        at: u8,
        depth: u8,
        used: u8,
        toks: u16,
        cur: Leg,
        out: &mut Vec<Leg>,
    ) {
        if at == 1 {
            out.push(cur);
            return;
        }
        if depth == 3 {
            return;
        }
        for i in 0..pairs.len() {
            if used & (1 << i) != 0 {
                continue;
            }
            let (a, b) = pairs[i];
            let (n, f) = if a == at {
                (b, true)
            } else if b == at {
                (a, false)
            } else {
                continue;
            };
            if toks & (1 << n) != 0 {
                continue;
            }
            let mut x = cur;
            x.hops[x.len as usize] = (i as u8, f);
            x.len += 1;
            rec(
                pairs,
                n,
                depth + 1,
                used | (1 << i),
                toks | (1 << n),
                x,
                out,
            )
        }
    }
    let mut o = Vec::new();
    rec(
        pairs,
        0,
        0,
        0,
        1,
        Leg {
            hops: [(0, false); 3],
            len: 0,
        },
        &mut o,
    );
    o
}

/// Enumerate positive-integer allocations without allocating a temporary list.
/// Three-leg path tuples are ordered and pairwise distinct, matching the
/// production solver. One- and two-leg plans retain the historical pair space.
fn for_each_allocation(
    path_count: usize,
    total: u128,
    max_splits: usize,
    mut visit: impl FnMut(&[(usize, u128)]),
) {
    let mut allocation = [(0usize, 0u128); 3];
    for index in 0..path_count {
        allocation[0] = (index, total);
        visit(&allocation[..1]);
        for first in 1..total {
            for second_index in 0..path_count {
                if max_splits >= 3 && second_index == index {
                    continue;
                }
                allocation[0].1 = first;
                allocation[1] = (second_index, total - first);
                visit(&allocation[..2]);
            }
        }
    }
    if max_splits < 3 {
        return;
    }
    for i in 0..path_count {
        for j in 0..path_count {
            if i == j {
                continue;
            }
            for k in 0..path_count {
                if k == i || k == j {
                    continue;
                }
                for a in 1..total {
                    for b in 1..(total - a) {
                        allocation[0] = (i, a);
                        allocation[1] = (j, b);
                        allocation[2] = (k, total - a - b);
                        visit(&allocation);
                    }
                }
            }
        }
    }
}

/// Best plan overall, best single path, and best plan whose legs share no pool.
#[derive(Default)]
struct Oracle {
    best: Option<Plan>,
    single: Option<Plan>,
    disjoint: Option<Plan>,
}

impl Oracle {
    /// Every path, ordered path pair and integer split. Ordered pairs cover both
    /// execution orders, which differ once the first leg moves a shared pool.
    fn new(base: SimGraph, legs: &[Leg], total: u128, exact_out: bool) -> Self {
        let run = |state: &mut SimGraph, leg: Leg, v: u128| {
            if exact_out {
                apply_out(state, leg, v).map(|t| t[0])
            } else {
                Some(apply_in(state, leg, v)[leg.len as usize])
            }
        };
        let keep = |slot: &mut Option<Plan>, plan: Plan| {
            let better = slot.is_none_or(|old| {
                if exact_out {
                    plan.value < old.value
                } else {
                    plan.value > old.value
                }
            });
            // A zero ExactIn output is not a plan.
            if better && plan.value > 0 {
                *slot = Some(plan);
            }
        };
        let mut found = Self::default();
        let shares = legs
            .iter()
            .map(|first| {
                legs.iter()
                    .map(|second| shares_pool(*first, *second))
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let mut visit = |allocation: &[(usize, u128)]| {
            let mut state = base;
            let mut value = 0;
            let mut feasible = true;
            for &(index, amount) in allocation {
                let Some(next) = run(&mut state, legs[index], amount) else {
                    feasible = false;
                    break;
                };
                value += next;
            }
            if feasible {
                let mut slots = [None; 2];
                for (slot, &part) in allocation.iter().enumerate() {
                    slots[slot] = Some(part);
                }
                let plan = Plan { value, legs: slots };
                keep(&mut found.best, plan);
                if allocation.len() == 1 {
                    keep(&mut found.single, plan);
                }
                let shared = allocation.len() == 2 && shares[allocation[0].0][allocation[1].0];
                if !shared {
                    keep(&mut found.disjoint, plan);
                }
            }
        };
        for_each_allocation(legs.len(), total, 2, &mut visit);
        found
    }

    fn record(&self, stats: &mut Stats) {
        let value = |plan: Option<Plan>| plan.map(|p| p.value);
        let split = value(self.best) != value(self.single);
        stats.split += usize::from(split);
        stats.shared += usize::from(split && value(self.best) != value(self.disjoint));
    }
}

fn shares_pool(a: Leg, b: Leg) -> bool {
    let b = &b.hops[..b.len as usize];
    a.hops[..a.len as usize]
        .iter()
        .any(|hop| b.iter().any(|other| hop.0 == other.0))
}

fn allocation_shares_pool(allocation: &[(usize, u128)], legs: &[Leg]) -> bool {
    allocation.iter().enumerate().any(|(i, &(index, _))| {
        allocation[i + 1..]
            .iter()
            .any(|&(other, _)| shares_pool(legs[index], legs[other]))
    })
}

fn same_path(edges: &[Edge], leg: &Leg, pools: &[Pool]) -> bool {
    edges.len() == leg.len as usize
        && edges
            .iter()
            .zip(&leg.hops)
            .all(|(edge, hop)| edge.pool_id == pools[hop.0 as usize].pool_id)
}

fn leg_of(edges: &[Edge], legs: &[Leg], pools: &[Pool]) -> Leg {
    *legs
        .iter()
        .find(|leg| same_path(edges, leg, pools))
        .expect("production route is outside the oracle's paths")
}

fn assert_trace(recorded: &[Amount], trace: Trace, leg: Leg, context: &str) {
    assert_trace_values(recorded, &trace[..=leg.len as usize], context);
}

fn assert_trace_values(recorded: &[Amount], trace: &[u128], context: &str) {
    let recorded: Vec<u128> = recorded.iter().map(units).collect();
    assert_eq!(recorded, trace, "{context}");
}

struct Random(u64);

impl Random {
    /// The low bits of this generator are weak, so use the high ones.
    fn range(&mut self, low: u64, high: u64) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        low + (self.0 >> 33) % (high - low + 1)
    }

    fn near(&mut self, value: u64) -> u64 {
        value * self.range(85, 115) / 100
    }

    fn extra_pool(&mut self, g: &mut SimGraph, tokens: u64, max: u64) {
        let a = self.range(0, tokens - 1);
        let b = (a + self.range(1, tokens - 1)) % tokens;
        g.add(a as u8, b as u8, self.range(1, max), self.range(1, max));
    }

    /// One third each: skewed general graphs, shallow parallel pools where a
    /// split wins, and two shallow pools feeding one shared deeper pool.
    fn graph(&mut self, kind: u64) -> (SimGraph, [u64; 2]) {
        let empty = SimPool {
            a: 0,
            b: 0,
            ra: 0,
            rb: 0,
        };
        let mut g = SimGraph {
            pools: [empty; MAX_POOLS],
            len: 0,
        };
        let (x, y) = (self.range(30, 100), self.range(30, 100));
        match kind {
            0 => {
                let tokens = self.range(2, 5);
                for _ in 0..self.range(2, 6) {
                    self.extra_pool(&mut g, tokens, 1_000_000_000);
                }
                (g, [1, 24])
            }
            1 => {
                g.add(0, 1, x, y);
                for _ in 0..self.range(1, 2) {
                    g.add(0, 1, self.near(x), self.near(y));
                }
                for _ in 0..self.range(0, 2) {
                    self.extra_pool(&mut g, 4, 400);
                }
                (g, [12, 24])
            }
            _ => {
                g.add(0, 2, x, y);
                g.add(0, 2, self.near(x), self.near(y));
                g.add(2, 1, self.range(1_000, 5_000), self.range(1_000, 5_000));
                if self.range(0, 1) == 1 {
                    g.add(0, 3, self.range(30, 400), self.range(30, 400));
                    g.add(3, 2, self.range(30, 400), self.range(30, 400));
                }
                (g, [16, 32])
            }
        }
    }
}

fn snapshot() -> &'static Snapshot {
    static S: OnceLock<Snapshot> = OnceLock::new();
    S.get_or_init(|| {
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
    })
}

fn pool(id: usize, a: u8, b: u8, ra: u64, rb: u64) -> Pool {
    let mut p = snapshot().pools[0].clone();
    let block = snapshot().reference.block.clone();
    p.pool_id = format!("0x{:040x}", id + 1);
    p.chain_key = "evm:31337".into();
    p.protocol = xone_domain::v2_swap::PROFILE.into();
    p.adapter_version = xone_domain::v2_swap::ADAPTER.into();
    let ta = format!("0x{:040x}", 0x100u16 + a as u16);
    let tb = format!("0x{:040x}", 0x100u16 + b as u16);
    if a <= b {
        p.token0 = ta;
        p.token1 = tb;
        p.reserve0 = amount(ra as u128);
        p.reserve1 = amount(rb as u128)
    } else {
        p.token0 = tb;
        p.token1 = ta;
        p.reserve0 = amount(rb as u128);
        p.reserve1 = amount(ra as u128)
    }
    p.v2 = Some(V2State {
        factory: format!("0x{}", "11".repeat(20)),
        code_sha256: xone_domain::v2_swap::PAIR_CODE_SHA256.into(),
        swap: Some(V2SwapState {
            raw_balance0: p.reserve0.clone(),
            raw_balance1: p.reserve1.clone(),
            block_timestamp_last: 0,
            price0_cumulative_last: Amount::zero(),
            price1_cumulative_last: Amount::zero(),
            unlocked: true,
            factory_code_sha256: xone_domain::v2_swap::FACTORY_CODE_SHA256.into(),
            bank_block_number: block.number_or_slot,
            bank_block_hash: block.hash,
            bank_unix_timestamp: block.timestamp_ms / 1000,
        }),
    });
    p
}

macro_rules! search_limited {
    ($result:expr) => {
        $result.budget_exhausted
            || $result.search_work_limit_hit
            || $result.traversal_limit_hit
            || $result.pool_limit_hit
            || $result.candidate_limit_dropped > 0
            || $result.dropped_labels > 0
    };
}

#[path = "random_graph_oracle/shared_order.rs"]
mod shared_order;

fn check_graph(seed: u64, sold: &mut Stats, bought: &mut Stats) {
    let mut random = Random(seed);
    let (g, [low, high]) = random.graph(seed % 3);
    let legs = enumerate(g);
    let pools: Vec<Pool> = g.pools[..g.len]
        .iter()
        .enumerate()
        .map(|(i, p)| pool(i, p.a, p.b, p.ra, p.rb))
        .collect();
    let graph = Graph::build(&pools).unwrap();
    // One part per unit makes the production grid every integer split
    // (`allocation_on_grid` in optimizer/src/lib.rs).
    let budget = |total: u128| Budget {
        split_parts: total as usize,
        max_hops: 3,
        max_candidates: 64,
        max_expansions: 10_000,
    };
    let limits = |total: u128| OptimizationLimits {
        parts: total as usize,
        max_splits: 2,
        max_evaluations: 10_000,
    };
    let execution = || OptimizationExecution {
        budget: None,
        funds: None,
    };

    let input = random.range(low, high) as u128;
    let oracle = Oracle::new(g, &legs, input, false);
    let context = format!(
        "seed={seed} input={input} pools={:?} paths={legs:?} oracle={:?}",
        g.rows(),
        oracle.best.map(|plan| (plan.value, plan.legs))
    );
    let search = xone_routing::search(&graph, &pools, SELL, BUY, &amount(input), budget(input));
    let search = search.unwrap();
    let result = optimize_with_limits(
        &pools,
        &search.candidates,
        &amount(input),
        &Amount::zero(),
        limits(input),
        execution(),
    );
    match (oracle.best, result) {
        (None, Err(_)) => sold.infeasible += 1,
        (None, Ok(found)) => {
            assert_eq!(units(&found.allocation.gross_buy_amount), 0, "{context}");
            sold.infeasible += 1;
        }
        (Some(_), Err(error)) => {
            assert!(search_limited!(search), "{context} undisclosed {error:?}")
        }
        (Some(best), Ok(found)) => {
            let allocation = &found.allocation;
            let context = format!("{context} production={:?}", allocation.routes);
            let mut state = g;
            let (mut paid, mut received) = (0, 0);
            for (k, route) in allocation.routes.iter().enumerate() {
                let leg = leg_of(&route.path.edges, &legs, &pools);
                let trace = apply_in(&mut state, leg, units(&route.amount_in));
                // A single route carries its own totals instead of a trace.
                if allocation.routes.len() > 1 || !allocation.route_amounts.is_empty() {
                    assert_trace(&allocation.route_amounts[k].amounts, trace, leg, &context);
                }
                assert_eq!(
                    units(&route.amount_out),
                    trace[leg.len as usize],
                    "{context}"
                );
                paid += trace[0];
                received += trace[leg.len as usize];
            }
            assert_eq!(paid, input, "{context}");
            assert_eq!(received, units(&allocation.gross_buy_amount), "{context}");
            assert!(received <= best.value, "{context}");
            // A path without output for the whole order has none for a part.
            let complete = legs.iter().all(|leg| {
                apply_in(&mut { g }, *leg, input)[leg.len as usize] == 0
                    || search
                        .candidates
                        .iter()
                        .any(|c| same_path(&c.edges, leg, &pools))
            });
            let exhaustive = found.grid_exhaustive && !found.budget_exhausted;
            if exhaustive && complete {
                assert_eq!(received, best.value, "{context}");
                sold.strict += 1;
                oracle.record(sold);
            } else {
                let disclosed = !exhaustive || search_limited!(search);
                assert!(received == best.value || disclosed, "{context}");
            }
        }
    }

    let target = random.range(low, high) as u128;
    let oracle = Oracle::new(g, &legs, target, true);
    let context = format!(
        "seed={seed} target={target} pools={:?} paths={legs:?} oracle={:?}",
        g.rows(),
        oracle.best.map(|plan| (plan.value, plan.legs))
    );
    let search = xone_routing::exact_out::search(
        &graph,
        &pools,
        SELL,
        BUY,
        &amount(target),
        budget(target),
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
        limits(target),
        execution(),
        &mut |_: &ExactOutAllocation| Ok(Some(Amount::zero())),
    );
    match (oracle.best, result) {
        (None, Err(_)) => bought.infeasible += 1,
        (None, Ok(_)) => panic!("{context} production found an infeasible plan"),
        (Some(_), Err(error)) => {
            assert!(search_limited!(search), "{context} undisclosed {error:?}")
        }
        (Some(best), Ok(found)) => {
            let found = found.optimization;
            let allocation = &found.allocation;
            let context = format!("{context} production={:?}", allocation.routes);
            let mut state = g;
            let (mut paid, mut received) = (0, 0);
            for route in &allocation.routes {
                let leg = leg_of(&route.edges, &legs, &pools);
                let trace = apply_out(&mut state, leg, units(route.output_target())).unwrap();
                assert_trace(&route.amounts, trace, leg, &context);
                paid += trace[0];
                received += trace[leg.len as usize];
            }
            assert_eq!(received, target, "{context}");
            assert_eq!(paid, units(&allocation.required_input), "{context}");
            assert!(paid >= best.value, "{context}");
            // A path that cannot deliver one unit cannot carry any part.
            let complete = legs.iter().all(|leg| {
                apply_out(&mut { g }, *leg, 1).is_none()
                    || search
                        .candidates
                        .iter()
                        .any(|c| same_path(&c.edges, leg, &pools))
            });
            let exhaustive = found.grid_exhaustive && !found.budget_exhausted;
            if exhaustive && complete {
                assert_eq!(paid, best.value, "{context}");
                bought.strict += 1;
                oracle.record(bought);
            } else {
                let disclosed = !exhaustive || search_limited!(search);
                assert!(paid == best.value || disclosed, "{context}");
            }
        }
    }
}

fn environment(name: &str, default: usize) -> usize {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

fn check_shard(shard: usize) {
    let graphs = environment("XONE_RANDOM_GRAPH_SEEDS", DEFAULT_GRAPHS);
    let start = environment("XONE_RANDOM_GRAPH_START", 0);
    let (mut sold, mut bought) = (Stats::default(), Stats::default());
    for seed in start + shard * graphs / SHARDS..start + (shard + 1) * graphs / SHARDS {
        check_graph(seed as u64, &mut sold, &mut bought);
    }
    println!("shard={shard} exact_in={sold:?} exact_out={bought:?}");
    if graphs == DEFAULT_GRAPHS && start == 0 {
        // About half of the smallest measured shard. Fewer means the graphs no
        // longer exercise splits and shared pools.
        for stats in [sold, bought] {
            assert!(stats.strict >= MIN_STRICT, "{stats:?}");
            assert!(stats.split >= MIN_SPLIT, "{stats:?}");
            assert!(stats.shared >= MIN_SHARED, "{stats:?}");
        }
    }
}

macro_rules! shards {
    ($($name:ident = $shard:expr),+ $(,)?) => {
        $(#[test]
        fn $name() {
            check_shard($shard);
        })+
    };
}

shards! {
    random_v2_graphs_match_oracle_0 = 0,
    random_v2_graphs_match_oracle_1 = 1,
    random_v2_graphs_match_oracle_2 = 2,
    random_v2_graphs_match_oracle_3 = 3,
    random_v2_graphs_match_oracle_4 = 4,
    random_v2_graphs_match_oracle_5 = 5,
    random_v2_graphs_match_oracle_6 = 6,
    random_v2_graphs_match_oracle_7 = 7,
}

#[test]
fn exact_out_rounding_adds_one_with_and_without_a_remainder() {
    // 1000 * 1000 * 1000 / (1000 * 997) = 1003.009..., then plus one.
    assert_eq!(amount_in(1000, 2000, 1000), Some(1004));
    // 997 * 1 * 1000 / (1 * 997) = 1000 exactly, and still plus one.
    assert_eq!(amount_in(997, 2, 1), Some(1001));
    assert_eq!(amount_in(997, 2, 2), None);
}
