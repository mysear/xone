//! Mixed quote graphs with independent ordered grid search and pool replay.
#[path = "random_mixed_exhaustive/graph.rs"]
mod graph;
#[path = "random_mixed_exhaustive/oracle.rs"]
mod oracle;
#[path = "random_mixed_exhaustive/pools.rs"]
mod pools;

use graph::{Case, Leg, Rng};
use num_traits::ToPrimitive;
use oracle::Grid;
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{Amount, Pool};
use xone_optimizer::{
    exact_out::{self, ExactOutAllocation},
    OptimizationExecution, OptimizationLimits,
};
use xone_routing::{Budget, Edge, Graph, SearchExecution};

const GRAPHS: usize = 418;
const PARTS: usize = 4;
const MAX_HOPS: usize = 2;
const SEED: u64 = 0x786f_6e65_6d69_7865;

fn amount(v: u128) -> Amount {
    Amount::checked(v.into()).unwrap()
}
fn units(v: &Amount) -> u128 {
    v.0.to_u128().unwrap()
}
fn token(i: u8) -> String {
    format!("0x{:040x}", 0x100 + u16::from(i))
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum Mode {
    In,
    Out,
}
impl Mode {
    fn better(self, v: u128, old: u128) -> bool {
        match self {
            Self::In => v > old,
            Self::Out => v < old,
        }
    }
    fn score(self, v: u128, cost: u128, n: usize) -> u128 {
        let fee = cost * n as u128;
        match self {
            Self::In => v.saturating_sub(fee),
            Self::Out => v + fee,
        }
    }
}

#[derive(Default, Debug)]
struct Stats {
    compared: usize,
    single: usize,
    objective_checks: usize,
    exhaustive: usize,
    truncated: usize,
    worse: usize,
    max_gap_ppb: u128,
    improved: usize,
    split: usize,
    triple: usize,
    shared: usize,
    stale_diff: usize,
    stale_output: usize,
    mixed: usize,
    no_route: usize,
    infeasible: usize,
    negative_controls: usize,
    curve_rejections: usize,
    different: usize,
    selected: BTreeMap<String, usize>,
}

#[derive(Default)]
struct Pick {
    value: u128,
    plan: Vec<(usize, u128)>,
    protocols: BTreeSet<String>,
    used: BTreeSet<usize>,
    shared: bool,
    stale_diff: bool,
    stale_output: bool,
}

impl Stats {
    fn record(&mut self, mode: Mode, cost: u128, gross: &Pick, net: &Pick) {
        self.compared += 1;
        let after_fee = |p: &Pick| mode.score(p.value, cost, p.plan.len());
        self.different += usize::from(
            gross.plan != net.plan
                && mode.better(gross.value, net.value)
                && mode.better(after_fee(net), after_fee(gross)),
        );
        self.split += usize::from(gross.plan.len().max(net.plan.len()) > 1);
        self.triple += usize::from(gross.plan.len().max(net.plan.len()) == 3);
        self.shared += usize::from(gross.shared || net.shared);
        self.stale_diff += usize::from(gross.stale_diff || net.stale_diff);
        self.stale_output += usize::from(gross.stale_output || net.stale_output);
        self.mixed += usize::from(gross.protocols.len().max(net.protocols.len()) > 1);
        for name in gross.protocols.union(&net.protocols) {
            *self.selected.entry(name.clone()).or_default() += 1;
        }
    }
}

fn path_id(c: &Case, edges: &[Edge]) -> usize {
    c.legs
        .iter()
        .position(|leg| {
            leg.len() == edges.len()
                && leg.iter().zip(edges).all(|(h, e)| {
                    let p = &c.pools[h.pool];
                    p.pool_id == e.pool_id
                        && p.protocol == e.protocol
                        && h.zero == e.zero_for_one
                        && e.to == if h.zero { &p.token1 } else { &p.token0 }.as_str()
                })
        })
        .expect("route outside independent simple paths")
}

struct Request<'a> {
    index: usize,
    case: &'a Case,
    mode: Mode,
    total: u128,
    cap: u128,
    grid: Grid,
}

impl Request<'_> {
    fn replay(
        &self,
        routes: Vec<(&[Edge], u128, u128, u128)>,
        traces: &[&[Amount]],
        surpluses: &[&BTreeMap<String, Amount>],
    ) -> (Pick, u128, u128) {
        let Self {
            case: c,
            mode,
            index,
            ..
        } = *self;
        assert!((1..=3).contains(&routes.len()));
        let mut pick = Pick::default();
        let mut state = c.pools.clone();
        let mut prod: BTreeMap<_, _> = c
            .pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect();
        let (mut assigned, mut paid, mut delivered) = (0, 0, 0);
        if routes.len() > 1 || routes[0].0.len() > 1 || mode == Mode::Out {
            assert_eq!(traces.len(), routes.len());
        }
        for (pos, (edges, size, input, output)) in routes.into_iter().enumerate() {
            let id = path_id(c, edges);
            assert!(!pick.plan.iter().any(|&(other, _)| other == id));
            let leg = &c.legs[id];
            let shared = leg.iter().any(|h| pick.used.contains(&h.pool));
            if shared && pos == 1 {
                let old = oracle::replay(&mut c.pools.clone(), leg, mode, size).unwrap();
                // The requested ExactOut is fixed. Also hold the actual payment
                // fixed and compare forward delivery before and after leg one.
                pick.stale_diff = old.value(mode)
                    != match mode {
                        Mode::In => output,
                        Mode::Out => input,
                    };
                pick.stale_output = match mode {
                    Mode::In => pick.stale_diff,
                    Mode::Out => {
                        let stale =
                            oracle::replay(&mut c.pools.clone(), leg, Mode::In, input).unwrap();
                        let current =
                            oracle::replay(&mut state.clone(), leg, Mode::In, input).unwrap();
                        stale.output() != current.output()
                    }
                };
            }
            let trace = oracle::replay(&mut state, leg, mode, size)
                .unwrap_or_else(|e| panic!("graph={index} {mode:?} leg={pos} rejected: {e}"));
            assert_eq!(
                trace.input(),
                input,
                "graph={index} {mode:?} leg={pos} required input"
            );
            assert_eq!(
                trace.output(),
                output,
                "graph={index} {mode:?} leg={pos} actual delivery"
            );
            if !traces.is_empty() {
                assert_eq!(
                    traces[pos], trace.amounts,
                    "graph={index} {mode:?} leg={pos} hop amounts"
                );
            }
            match mode {
                Mode::In => {
                    let q = xone_routing::evaluate_path(&mut prod, edges, &amount(size)).unwrap();
                    assert_eq!(units(&q), output);
                }
                Mode::Out => {
                    assert_eq!(surpluses[pos], &trace.surplus);
                    assert!(output >= size);
                    let q = xone_routing::exact_out::evaluate_path_context(
                        &mut prod,
                        edges,
                        &amount(size),
                        None,
                    )
                    .unwrap();
                    assert_eq!(q.amounts, trace.amounts);
                    assert_eq!(q.output_target(), &amount(size));
                }
            }
            for p in &state {
                let actual = &prod[&p.pool_id];
                assert_eq!(
                    (&actual.reserve0, &actual.reserve1),
                    (&p.reserve0, &p.reserve1),
                    "graph={index} {mode:?} leg={pos} {} reserves",
                    p.pool_id
                );
                assert_eq!(
                    actual, p,
                    "graph={index} {mode:?} leg={pos} {} complete post-state",
                    p.pool_id
                );
            }
            pick.shared |= shared;
            for h in leg {
                pick.used.insert(h.pool);
                pick.protocols.insert(c.pools[h.pool].protocol.clone());
            }
            pick.plan.push((id, size));
            assigned += size;
            paid += input;
            delivered += output;
        }
        assert_eq!(
            assigned, self.total,
            "graph={index} {mode:?} split conservation"
        );
        pick.value = match mode {
            Mode::In => delivered,
            Mode::Out => paid,
        };
        (pick, paid, delivered)
    }

    fn compare(
        &self,
        stats: &mut Stats,
        cost: u128,
        value: u128,
        exhaustive: bool,
        truncated: bool,
    ) {
        let Self {
            index,
            mode,
            ref grid,
            ..
        } = *self;
        if let Some(single) = grid.single(mode, cost) {
            assert!(
                !mode.better(single, value),
                "graph={index} {mode:?} cost={cost} worse than single: actual={value} single={single}"
            );
            stats.single += 1;
        }
        let best = grid.best(mode, cost).unwrap();
        stats.objective_checks += 1;
        stats.exhaustive += usize::from(exhaustive);
        stats.truncated += usize::from(truncated);
        stats.improved += usize::from(mode.better(value, best));
        if mode.better(best, value) {
            // A completed grid or absence of a disclosed cut permits zero loss.
            assert!(
                !exhaustive && truncated,
                "graph={index} {mode:?} cost={cost} worse than grid: actual={value} grid={best} exhaustive={exhaustive} truncated={truncated}"
            );
            stats.worse += 1;
            stats.max_gap_ppb = stats
                .max_gap_ppb
                .max((best.abs_diff(value) * 1_000_000_000).div_ceil(best));
        }
    }

    fn candidates<'a>(&self, paths: impl Iterator<Item = &'a [Edge]>, limited: bool) {
        let ids: Vec<_> = paths.map(|edges| path_id(self.case, edges)).collect();
        if !limited {
            for id in &self.grid.full_paths {
                assert!(
                    ids.contains(id),
                    "graph={} {:?} missing feasible path {id}, retained={ids:?}",
                    self.index,
                    self.mode
                );
            }
        }
    }

    fn run(&self, graph: &Graph, r: &mut Rng, stats: &mut Stats) {
        let Self {
            index,
            case: c,
            mode,
            total,
            cap,
            ref grid,
        } = *self;
        let raw = grid.best(mode, 0);
        let cost = raw
            .map(|v| r.sample(v, 500))
            .unwrap_or_else(|| r.sample(total, 500));
        let budget = Budget {
            max_hops: MAX_HOPS,
            split_parts: PARTS,
            max_candidates: 32,
            max_expansions: 512,
        };
        let limits = OptimizationLimits {
            parts: PARTS,
            max_splits: 3,
            // At most 4 + 12*3 + 24*3 = 112 ordered grid plans.
            max_evaluations: 160,
        };
        let exec = || OptimizationExecution {
            funds: None,
            budget: None,
        };
        let (sell, buy) = (token(0), token(1));
        let total = amount(total);
        let mut picks = Vec::new();
        macro_rules! limited {
            ($s:expr) => {
                $s.budget_exhausted
                    || $s.search_work_limit_hit
                    || $s.traversal_limit_hit
                    || $s.pool_limit_hit
                    || $s.candidate_limit_dropped > 0
                    || $s.dropped_labels > 0
            };
        }
        match mode {
            Mode::In => {
                let search =
                    xone_routing::search(graph, &c.pools, &sell, &buy, &total, budget).unwrap();
                let cut = limited!(search);
                self.candidates(search.candidates.iter().map(|q| q.edges.as_slice()), cut);
                for fee in [0, cost] {
                    let res = xone_optimizer::optimize_with_limits(
                        &c.pools,
                        &search.candidates,
                        &total,
                        &amount(fee),
                        limits,
                        exec(),
                    );
                    match (raw, res) {
                        (None, Err(e)) => assert_eq!(
                            e.0,
                            if search.candidates.is_empty() {
                                "NO_ROUTE"
                            } else {
                                "NO_EXECUTABLE_ALLOCATION"
                            },
                            "graph={index}"
                        ),
                        (Some(_), Err(e)) => {
                            panic!("graph={index} ExactIn fee={fee} rejected feasible plan: {e:?}")
                        }
                        (None, Ok(_)) => panic!("graph={index} ExactIn optimizer only route"),
                        (Some(_), Ok(found)) => {
                            let a = &found.allocation;
                            let routes = a
                                .routes
                                .iter()
                                .map(|q| {
                                    assert_eq!(
                                        (&q.amount_in, &q.amount_out),
                                        (&q.path.amount_in, &q.path.amount_out)
                                    );
                                    (
                                        q.path.edges.as_slice(),
                                        units(&q.amount_in),
                                        units(&q.amount_in),
                                        units(&q.amount_out),
                                    )
                                })
                                .collect();
                            let traces: Vec<_> = a
                                .route_amounts
                                .iter()
                                .map(|q| q.amounts.as_slice())
                                .collect();
                            let (pick, input, output) = self.replay(routes, &traces, &[]);
                            assert_eq!(a.refund, Amount::zero());
                            assert_eq!(a.sell_amount, total);
                            assert_eq!(input, self.total);
                            assert_eq!(output, units(&a.gross_buy_amount));
                            let score = mode.score(output, fee, a.routes.len());
                            assert_eq!(score, units(&a.net_buy_amount));
                            self.compare(
                                stats,
                                fee,
                                score,
                                found.grid_exhaustive,
                                cut || found.budget_exhausted,
                            );
                            picks.push(pick);
                        }
                    }
                }
            }
            Mode::Out => {
                let search = xone_routing::exact_out::search(
                    graph,
                    &c.pools,
                    &sell,
                    &buy,
                    &total,
                    budget,
                    SearchExecution {
                        funds: None,
                        control: None,
                        max_pools_per_hop: None,
                    },
                )
                .unwrap();
                let cut = limited!(search);
                self.candidates(search.candidates.iter().map(|q| q.edges.as_slice()), cut);
                for fee in [0, cost] {
                    let max = amount(cap);
                    let res = if fee == 0 {
                        exact_out::optimize_with_limits(
                            &c.pools,
                            &search.candidates,
                            &total,
                            &max,
                            limits,
                            exec(),
                        )
                    } else {
                        exact_out::optimize_with_costs(
                            &c.pools,
                            &search.candidates,
                            &total,
                            &max,
                            limits,
                            exec(),
                            &mut |a: &ExactOutAllocation| {
                                Ok(Some(amount(fee * a.routes.len() as u128)))
                            },
                        )
                        .map(|priced| {
                            let a = &priced.optimization.allocation;
                            let charge = fee * a.routes.len() as u128;
                            assert!(priced.ranking.cost_adjustment_applied);
                            assert_eq!(
                                priced.ranking.selected_cost_token_units,
                                Some(amount(charge))
                            );
                            assert_eq!(
                                priced.ranking.signed_objective_token_units,
                                Some((units(&a.required_input) + charge).to_string())
                            );
                            priced.optimization
                        })
                    };
                    match (raw, res) {
                        (None, Err(e)) => assert_eq!(
                            e.0,
                            if grid.too_expensive > 0 {
                                "EXACT_OUT_MAX_INPUT"
                            } else {
                                "NO_ROUTE"
                            },
                            "graph={index}"
                        ),
                        (Some(_), Err(e)) => {
                            panic!("graph={index} ExactOut fee={fee} rejected feasible plan: {e:?}")
                        }
                        (None, Ok(_)) => panic!("graph={index} ExactOut optimizer only route"),
                        (Some(_), Ok(found)) => {
                            let a = &found.allocation;
                            let routes = a
                                .routes
                                .iter()
                                .map(|q| {
                                    (
                                        q.edges.as_slice(),
                                        units(q.output_target()),
                                        units(&q.amount_in),
                                        units(&q.amount_out),
                                    )
                                })
                                .collect();
                            let traces: Vec<_> =
                                a.routes.iter().map(|q| q.amounts.as_slice()).collect();
                            let surplus: Vec<_> =
                                a.routes.iter().map(|q| &q.intermediate_surplus).collect();
                            let (pick, input, output) = self.replay(routes, &traces, &surplus);
                            assert_eq!(a.target_output, total);
                            assert_eq!(units(&a.required_input), input);
                            assert_eq!(units(a.gross_output()), output);
                            assert_eq!(a.input_budget, max);
                            assert_eq!(input + units(&a.unused_input_budget), cap);
                            self.compare(
                                stats,
                                fee,
                                mode.score(input, fee, a.routes.len()),
                                found.grid_exhaustive,
                                cut || found.budget_exhausted,
                            );
                            picks.push(pick);
                        }
                    }
                }
            }
        }
        stats.curve_rejections += grid.curve_rejections;
        if raw.is_some() {
            assert_eq!(picks.len(), 2);
            stats.record(mode, cost, &picks[0], &picks[1]);
        } else if c.legs.is_empty() {
            stats.no_route += 1;
        } else {
            assert!(grid.rejected + grid.too_expensive > 0);
            stats.infeasible += 1;
        }
    }
}

fn check(index: usize) -> (Stats, Stats, Option<Vec<(usize, usize)>>) {
    let mut r = Rng(SEED ^ index as u64);
    let c = graph::generate(index, &mut r);
    let graph = Graph::build(&c.pools).unwrap();
    let total = r.sample(c.shallow, 5000);
    let mut sold = Stats::default();
    let mut bought = Stats::default();
    let grid = oracle::enumerate(&c, Mode::In, total, 0);
    Request {
        case: &c,
        index,
        mode: Mode::In,
        total,
        cap: 0,
        grid,
    }
    .run(&graph, &mut r, &mut sold);

    // The ExactOut budget is denominated in SELL. Maximize BUY under that
    // budget by exhaustive forward execution on the ordered input grid.
    let cap = c.shallow * u128::from(r.range(1500, 2900)) / 10000;
    let capacity = oracle::enumerate(&c, Mode::In, cap, 0).best(Mode::In, 0);
    let base = if c.legs.is_empty() {
        assert!(capacity.is_none());
        c.buy_scale * r.depth()
    } else {
        capacity.expect("positive delivery under input budget")
    };
    let target = r.sample(base, 8000);
    let grid = oracle::enumerate(&c, Mode::Out, target, cap);
    Request {
        case: &c,
        index,
        mode: Mode::Out,
        total: target,
        cap,
        grid,
    }
    .run(&graph, &mut r, &mut bought);
    // Separate controls on single-path weighted graphs. These are never
    // counted as random successes or used to choose future samples. The
    // weighted vault caps both sides of a swap at 30% (net input or output).
    if c.legs.len() == 1 && c.legs[0].len() == 1 && c.pools[c.legs[0][0].pool].weighted.is_some() {
        let pool = &c.pools[c.legs[0][0].pool];
        for (mode, reserve, stats) in [
            (Mode::In, &pool.reserve0, &mut sold),
            (Mode::Out, &pool.reserve1, &mut bought),
        ] {
            let total = units(reserve) * u128::from(r.range(3200, 4900)) / 10000;
            let grid = oracle::enumerate(&c, mode, total, u128::MAX);
            assert_eq!(grid.rejected, 1);
            assert!(grid.best(mode, 0).is_none());
            let mut control = Stats::default();
            Request {
                case: &c,
                index,
                mode,
                total,
                cap: u128::MAX,
                grid,
            }
            .run(&graph, &mut r, &mut control);
            assert_eq!(control.infeasible, 1);
            stats.negative_controls += 1;
        }
    }
    let disconnected = c.legs.is_empty().then_some(c.topology);
    (sold, bought, disconnected)
}

impl Stats {
    fn merge(&mut self, other: Stats) {
        self.max_gap_ppb = self.max_gap_ppb.max(other.max_gap_ppb);
        macro_rules! sum {
            ($($field:ident),*) => { $(self.$field += other.$field;)* };
        }
        sum!(
            compared,
            single,
            objective_checks,
            exhaustive,
            truncated,
            worse,
            improved,
            split,
            triple,
            shared,
            stale_diff,
            stale_output,
            mixed,
            no_route,
            infeasible,
            negative_controls,
            curve_rejections,
            different
        );
        for (k, v) in other.selected {
            *self.selected.entry(k).or_default() += v;
        }
    }
}

#[test]
fn random_mixed_protocol_graphs_match_independent_exhaustive_oracle() {
    let run = |start| (start..GRAPHS).step_by(3).map(check).collect::<Vec<_>>();
    let batches = std::thread::scope(|s| {
        let second = s.spawn(|| run(1));
        let third = s.spawn(|| run(2));
        [run(0), second.join().unwrap(), third.join().unwrap()]
    });
    let mut sold = Stats::default();
    let mut bought = Stats::default();
    let mut topologies = BTreeSet::new();
    for batch in batches {
        for (a, b, t) in batch {
            sold.merge(a);
            bought.merge(b);
            if let Some(t) = t {
                topologies.insert(t);
            }
        }
    }
    println!(
        "graphs={GRAPHS} unique disconnected or over-hop={}\nExactIn {sold:?}\nExactOut {bought:?}",
        topologies.len()
    );
    assert!(topologies.len() >= 20);
    for s in [&sold, &bought] {
        assert_eq!(s.compared + s.no_route + s.infeasible, GRAPHS);
        assert!(s.compared >= 300 && s.single >= 600);
        assert_eq!(s.objective_checks, s.compared * 2);
        assert!(s.split >= 100 && s.shared >= 40 && s.stale_diff >= 40 && s.triple >= 20);
        assert!(s.no_route >= 20 && s.different >= 20);
        assert!(s.worse * 10 <= s.objective_checks);
        assert!(s.truncated * 10 <= s.objective_checks);
        assert!(s.mixed >= 100);
        assert!(s.stale_output >= 40);
        assert!(s.negative_controls >= 10);
        assert_eq!(s.selected.len(), 8);
        for (name, n) in &s.selected {
            assert!(*n >= 20, "{name} {n}");
        }
    }
}
