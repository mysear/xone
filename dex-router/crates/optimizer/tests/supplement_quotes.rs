//! Compare each order against the exact same solver, budget and fee schedule
//! with only the retained main-search prefix. An aggregate miss rate alone
//! would hide losses on orders that were already well served.
#[path = "supplement_quotes/fixtures.rs"]
mod fixtures;

use fixtures::{amount, BUY, SELL};
use num_traits::ToPrimitive;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
use xone_optimizer::{
    cost_scoring::{CandidateChecks, CandidateCost},
    exact_out as out, ExactInCandidates, OptimizationExecution, OptimizationLimits,
    RefinementExecution,
};
use xone_routing::{
    exact_out, Budget, Graph, SearchExecution, SearchResult, SplitRefinement, SupplementStats,
};

const DEFAULT: Budget = Budget {
    split_parts: 20,
    max_hops: 3,
    max_candidates: 32,
    max_expansions: 1000,
};

fn cutoff() -> Instant {
    Instant::now() + Duration::from_secs(60)
}

fn runtime() -> OptimizationExecution<'static> {
    OptimizationExecution {
        budget: None,
        funds: None,
    }
}

struct Order<'a> {
    pools: &'a [Pool],
    size: &'a Amount,
    limits: OptimizationLimits,
    fees: bool,
}

#[derive(Debug, Default)]
struct Outcome {
    single: Option<u128>,
    objective: Option<i128>,
    legs: usize,
}

struct Comparison {
    original: Outcome,
    extended: Outcome,
    stats: SupplementStats,
}

fn fee(hops: usize) -> Amount {
    amount(3 + 7 * hops as u128)
}

impl Order<'_> {
    fn exact_in(&self, result: &SearchResult) -> Outcome {
        if result.candidates.is_empty() {
            return Outcome::default();
        }
        let single = result
            .candidates
            .iter()
            .filter(|q| q.amount_in == *self.size)
            .map(|q| q.amount_out.0.to_u128().unwrap())
            .max();
        let paths = ExactInCandidates::from_search(result);
        let solved = if self.fees {
            xone_optimizer::optimize_with_budgeted_candidate_checks(
                self.pools,
                paths,
                self.size,
                self.limits,
                RefinementExecution {
                    execution: runtime(),
                    refine_until: cutoff(),
                },
                CandidateChecks {
                    priced_seed: result.priced_seed,
                    max_plans: None,
                    evaluate: &mut |allocation| {
                        Ok(CandidateCost::Priced(fee(allocation
                            .routes
                            .iter()
                            .map(|r| r.path.edges.len())
                            .sum())))
                    },
                },
            )
            .unwrap()
            .optimization
        } else {
            xone_optimizer::optimize_with_refinement_cutoff(
                self.pools,
                paths,
                self.size,
                &Amount::zero(),
                self.limits,
                runtime(),
                cutoff(),
            )
            .unwrap()
        };
        assert!(!solved.refinement_deadline_hit);
        assert!(solved.evaluations <= self.limits.max_evaluations);
        let routes = &solved.allocation.routes;
        let mut net = solved.allocation.gross_buy_amount.0.to_i128().unwrap();
        if self.fees {
            net -= fee(routes.iter().map(|r| r.path.edges.len()).sum())
                .0
                .to_i128()
                .unwrap();
        }
        Outcome {
            single,
            objective: Some(net),
            legs: routes.len(),
        }
    }

    fn exact_out(&self, result: &exact_out::ExactOutSearchResult, cap: &Amount) -> Outcome {
        let paths = &result.candidates;
        if paths.is_empty() {
            return Outcome::default();
        }
        let single = paths
            .iter()
            .filter(|q| q.output_target() == self.size)
            .map(|q| q.amount_in.0.to_u128().unwrap())
            .min();
        let solved = if self.fees {
            out::optimize_with_costs(
                self.pools,
                paths,
                self.size,
                cap,
                self.limits,
                runtime(),
                &mut |allocation| {
                    Ok(Some(fee(allocation
                        .routes
                        .iter()
                        .map(|r| r.edges.len())
                        .sum())))
                },
            )
            .unwrap()
            .optimization
        } else {
            out::optimize_with_limits(self.pools, paths, self.size, cap, self.limits, runtime())
                .unwrap()
        };
        assert!(!solved.refinement_deadline_hit);
        assert!(solved.evaluations <= self.limits.max_evaluations);
        let routes = &solved.allocation.routes;
        let mut net = solved.allocation.required_input.0.to_i128().unwrap();
        if self.fees {
            net += fee(routes.iter().map(|r| r.edges.len()).sum())
                .0
                .to_i128()
                .unwrap();
        }
        Outcome {
            single,
            objective: Some(net),
            legs: routes.len(),
        }
    }

    fn compare(&self, graph: &Graph, reverse: bool) -> Comparison {
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: None,
            funds: None,
        };
        let refine = SplitRefinement {
            cutoff: cutoff(),
            max_splits: self.limits.max_splits,
        };
        if reverse {
            let cap = amount(u128::MAX);
            let mut result = exact_out::search_with_refinement_cutoff(
                graph,
                self.pools,
                (SELL, BUY),
                (self.size, &cap),
                DEFAULT,
                execution,
                refine,
            )
            .unwrap();
            let extended = self.exact_out(&result, &cap);
            let stats = result.supplement;
            let original_len = result.candidates.len() - stats.added;
            result.candidates = result.candidates.main_candidates();
            result.supplement = SupplementStats::default();
            assert_eq!(result.candidates.len(), original_len);
            let original = self.exact_out(&result, &cap);
            Comparison {
                original,
                extended,
                stats,
            }
        } else {
            let mut result = xone_routing::search_with_refinement_cutoff(
                graph,
                self.pools,
                (SELL, BUY),
                self.size,
                DEFAULT,
                execution,
                refine,
            )
            .unwrap();
            let extended = self.exact_in(&result);
            let stats = result.supplement;
            let original_len = result.candidates.len() - stats.added;
            result.candidates = result.candidates.main_candidates();
            result.supplement = SupplementStats::default();
            assert_eq!(result.candidates.len(), original_len);
            let original = self.exact_in(&result);
            Comparison {
                original,
                extended,
                stats,
            }
        }
    }
}

#[derive(Default)]
struct Counts {
    requests: usize,
    with_fees: usize,
    ran: usize,
    added: usize,
    price_max: usize,
    reference: usize,
    missed_before: usize,
    missed_after: usize,
    gap: f64,
    improved: usize,
    worse_single: usize,
    worse_final: usize,
}

fn worse<T: Ord>(reverse: bool, old: Option<T>, new: Option<T>) -> bool {
    old.is_some_and(|old| new.is_none_or(|new| if reverse { new > old } else { new < old }))
}

struct Row {
    class: &'static str,
    reverse: bool,
    oracle: Option<u128>,
    fees: bool,
    comparison: Comparison,
}

fn run(full: bool, worker: usize) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut sample = |class: &'static str,
                      index: usize,
                      pools: &[Pool],
                      graph: &Graph,
                      size: &Amount,
                      reverse: bool,
                      oracle: Option<u128>| {
        // Include the configured default and two smaller work limits, where
        // an added route can change which allocations get replayed.
        let max_evaluations = if full { [64, 256, 1000][index % 3] } else { 64 };
        let fees = (index / 3).is_multiple_of(3);
        let order = Order {
            pools,
            size,
            limits: OptimizationLimits {
                parts: DEFAULT.split_parts,
                max_splits: 4,
                max_evaluations,
            },
            fees,
        };
        let comparison = order.compare(graph, reverse);
        let Comparison {
            original,
            extended,
            stats,
        } = &comparison;
        if worse(reverse, original.single, extended.single)
            || worse(reverse, original.objective, extended.objective)
        {
            eprintln!("regression class={class} index={index} size={size} reverse={reverse} fees={fees} max_evaluations={max_evaluations} original={original:?} extended={extended:?} stats={stats:?}");
        }
        assert!(extended.objective.is_some());
        if class == "capacity" {
            assert_eq!(oracle, None);
            assert!(original.legs >= 2 && extended.legs >= 2);
        } else {
            assert!(oracle.is_some());
            assert!(
                !worse(reverse, extended.single, oracle),
                "single beats exhaustive optimum in {class}/{index}"
            );
            if matches!(class, "hubs" | "parallel") {
                assert!(extended.single.is_some(), "lost {class}/{index}");
            }
        }
        rows.push(Row {
            class,
            reverse,
            oracle,
            fees,
            comparison,
        });
    };
    if full {
        fixtures::shard(true, worker, 4, &mut sample);
    } else {
        fixtures::cases(false, &mut sample);
    }
    rows
}

fn verify(rows: Vec<Row>, full: bool) {
    let mut groups = BTreeMap::<_, Counts>::new();
    if full {
        assert!(rows.len() >= 2_000);
    }
    for Row {
        class,
        reverse,
        oracle,
        fees,
        comparison,
    } in rows
    {
        let Comparison {
            original,
            extended,
            stats,
        } = comparison;
        let c = groups.entry((class, reverse)).or_default();
        c.requests += 1;
        c.with_fees += usize::from(fees);
        c.ran += usize::from(stats.ran);
        c.added += stats.added;
        c.price_max = c.price_max.max(stats.prices);
        c.improved += usize::from(worse(reverse, extended.objective, original.objective));
        c.worse_single += usize::from(worse(reverse, original.single, extended.single));
        c.worse_final += usize::from(worse(reverse, original.objective, extended.objective));
        if let Some(best) = oracle {
            c.reference += 1;
            c.missed_before += usize::from(original.single != Some(best));
            c.missed_after += usize::from(extended.single != Some(best));
            c.gap += extended
                .single
                .map_or(1.0, |v| v.abs_diff(best) as f64 / best as f64);
        }
    }
    assert_eq!(groups.len(), 16);
    for ((name, reverse), c) in &groups {
        let mean_gap = c.gap / c.reference.max(1) as f64;
        let side = if *reverse { "out" } else { "in" };
        println!("{name}/{side} n={} fees={} ran={} added={} max_prices={} oracle={} miss={}->{} mean_gap={mean_gap:.6} improved={} worse_single={} worse_final={}",
            c.requests, c.with_fees, c.ran, c.added, c.price_max, c.reference,
            c.missed_before, c.missed_after, c.improved, c.worse_single, c.worse_final);
    }
    for ((name, reverse), c) in groups {
        assert_eq!(
            (c.worse_single, c.worse_final),
            (0, 0),
            "{name} reverse={reverse}"
        );
        assert!(c.missed_after <= c.missed_before);
        if full && name == "g32" {
            assert!(c.missed_after * 100 <= 2 * c.reference);
        }
        if matches!(name, "parallel" | "hubs") {
            assert!(c.gap <= 0.01 * c.reference as f64);
        }
    }
}

#[test]
fn supplement_never_worsens_single_or_allocation() {
    verify(run(false, 0), false);
}

#[test]
#[ignore = "release statistics for 2,032 paired searches and optimizer runs"]
fn supplement_full_statistics() {
    let rows = std::thread::scope(|scope| {
        (0..4)
            .map(|worker| scope.spawn(move || run(true, worker)))
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    });
    verify(rows, true);
}

// A single replay must retain a profitable direct order even though the
// appended two-hop path has a better gross price. With two replays the
// additional execution can compete, provided its fee is known.
fn costed_order(reverse: bool) {
    let pools = [
        fixtures::pair(0, 0, 3, 1_000_000, 1_000_000),
        fixtures::pair(1, 0, 1, 1_000_000, 1_000_000),
        fixtures::pair(2, 1, 3, 1_000_000, 1_500_000),
    ];
    let graph = Graph::build(&pools).unwrap();
    let order = amount(10_000);
    let cap = amount(20_000);
    let budget = Budget {
        max_hops: 2,
        max_candidates: 1,
        max_expansions: 1,
        split_parts: 1,
    };
    let search = SearchExecution {
        max_pools_per_hop: None,
        control: None,
        funds: None,
    };
    let forward = xone_routing::search(&graph, &pools, SELL, BUY, &order, budget).unwrap();
    let backward = exact_out::search(&graph, &pools, SELL, BUY, &order, budget, search).unwrap();
    assert_eq!(
        (forward.supplement.added, backward.supplement.added),
        (1, 1)
    );
    assert!(forward.candidates[1].amount_out > forward.candidates[0].amount_out);
    assert!(backward.candidates[1].amount_in < backward.candidates[0].amount_in);
    for (max_evaluations, extra_fee) in [(1, Some(5000)), (2, None), (2, Some(0))] {
        let limits = OptimizationLimits {
            parts: 1,
            max_splits: 1,
            max_evaluations,
        };
        let cost = |len| {
            if len == 1 {
                Some(amount(0))
            } else {
                extra_fee.map(amount)
            }
        };
        let quote = |main_only: bool| {
            if reverse {
                let main = backward.candidates.main_candidates();
                let paths = if main_only {
                    &main
                } else {
                    &backward.candidates
                };
                let result = out::optimize_with_costs(
                    &pools,
                    paths,
                    &order,
                    &cap,
                    limits,
                    runtime(),
                    &mut |a| Ok(cost(a.routes[0].edges.len())),
                )
                .unwrap();
                assert!(result.optimization.evaluations <= max_evaluations);
                result
                    .ranking
                    .signed_objective_token_units
                    .unwrap()
                    .parse::<i128>()
                    .unwrap()
            } else {
                let main = forward.candidates.main_candidates();
                let paths = if main_only {
                    &main
                } else {
                    &forward.candidates
                };
                let result = xone_optimizer::optimize_with_costs(
                    &pools,
                    paths,
                    &order,
                    limits,
                    runtime(),
                    &mut |a| Ok(cost(a.routes[0].path.edges.len())),
                )
                .unwrap();
                assert!(result.optimization.evaluations <= max_evaluations);
                result
                    .ranking
                    .signed_objective_token_units
                    .unwrap()
                    .parse::<i128>()
                    .unwrap()
            }
        };
        let (main, all) = (quote(true), quote(false));
        if extra_fee == Some(0) {
            assert!(if reverse { all < main } else { all > main });
        } else {
            assert_eq!(
                all, main,
                "reverse={reverse} max_evaluations={max_evaluations} extra_fee={extra_fee:?}"
            );
        }
    }
}

#[test]
fn supplement_preserves_exact_in_net_with_one_replay() {
    costed_order(false);
}

#[test]
fn supplement_preserves_exact_out_net_with_one_replay() {
    costed_order(true);
}
