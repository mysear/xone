#![allow(clippy::too_many_arguments)]
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
#[path = "support/recall.rs"]
mod recall;
use recall::{make_graph, pool, token, G, P};
use xone_routing::{
    exact_out, search_with_refinement_cutoff, search_with_refinement_cutoff_and_exclusions, Budget, Edge, Graph, SearchControl, SearchExecution,
    MAX_SUPPLEMENT_PRICES,
};
const FEE_NUM: u128 = 997;
const FEE_DEN: u128 = 1000;
#[rustfmt::skip]
const DEFAULT: Budget = Budget { split_parts: 20, max_hops: 3, max_candidates: 32, max_expansions: 1000 };
const BUCKETS: [usize; 4] = [4, 8, 16, 32];
const QUOTES: [u128; 3] = [1, 10, 100];
#[derive(Clone, Debug)]
struct TokenPath {
    tokens: Vec<usize>,
}
#[derive(Clone, Copy)]
struct Case {
    name: &'static str,
    budget: Budget,
    max_pools_per_hop: Option<usize>,
}
#[derive(Default)]
struct Diag {
    candidates: Vec<(u128, Vec<String>)>,
    budget_exhausted: bool,
    dropped_labels: usize,
    pool_limit_hit: bool,
    expansions: usize,
    candidate_limit_dropped: usize,
    search_work_limit_hit: bool,
    traversal_limit_hit: bool,
    refinement_deadline: bool,
    elapsed_ms: u128,
}
struct Sample {
    exact_out: bool,
    hit: bool,
    gap_ppm: u128,
    expansions: usize,
    expansion_limit_hit: bool,
    elapsed_ms: u128,
    bucket: usize,
}
#[derive(Clone)]
struct Fixture {
    g: G,
    pools: Vec<Pool>,
    graph: Graph,
    paths: Vec<TokenPath>,
    bucket: usize,
}
fn v2_out(reserve_in: u128, reserve_out: u128, input_amount: u128) -> u128 {
    reserve_out * input_amount * FEE_NUM / (reserve_in * FEE_DEN + input_amount * FEE_NUM)
}
fn v2_input(reserve_in: u128, reserve_out: u128, output_amount: u128) -> Option<u128> {
    (output_amount < reserve_out).then(|| {
        reserve_in * output_amount * FEE_DEN / ((reserve_out - output_amount) * FEE_NUM) + 1
    })
}
fn amount(value: u128) -> Amount {
    value.to_string().parse().unwrap()
}
fn units(value: &Amount) -> u128 {
    value.to_string().parse().unwrap()
}
fn token_paths(g: &G, sell: usize, buy: usize) -> Vec<TokenPath> {
    fn visit(
        g: &G,
        at: usize,
        buy: usize,
        depth: usize,
        seen: u128,
        path: &mut Vec<usize>,
        output: &mut Vec<TokenPath>,
    ) {
        if at == buy {
            output.push(TokenPath {
                tokens: path.clone(),
            });
            return;
        }
        if depth == 3 {
            return;
        }
        let mut nexts = BTreeSet::new();
        for pool in &g.pools {
            if pool.a == at {
                nexts.insert(pool.b);
            }
            if pool.b == at {
                nexts.insert(pool.a);
            }
        }
        for next in nexts {
            if seen & (1u128 << next) != 0 {
                continue;
            }
            path.push(next);
            visit(
                g,
                next,
                buy,
                depth + 1,
                seen | (1u128 << next),
                path,
                output,
            );
            path.pop();
        }
    }
    let mut output = Vec::new();
    visit(g, sell, buy, 0, 1u128 << sell, &mut vec![sell], &mut output);
    output
}
fn best_in(g: &G, a: usize, b: usize, value: u128) -> (u128, usize) {
    g.pools
        .iter()
        .enumerate()
        .filter_map(|(index, pool)| {
            if pool.a == a && pool.b == b {
                Some((v2_out(pool.ra, pool.rb, value), index))
            } else if pool.a == b && pool.b == a {
                Some((v2_out(pool.rb, pool.ra, value), index))
            } else {
                None
            }
        })
        .max_by_key(|entry| entry.0)
        .unwrap()
}
fn best_out(g: &G, a: usize, b: usize, value: u128) -> Option<(u128, usize)> {
    g.pools
        .iter()
        .enumerate()
        .filter_map(|(index, pool)| {
            if pool.a == a && pool.b == b {
                v2_input(pool.ra, pool.rb, value).map(|v| (v, index))
            } else if pool.a == b && pool.b == a {
                v2_input(pool.rb, pool.ra, value).map(|v| (v, index))
            } else {
                None
            }
        })
        .min_by_key(|entry| entry.0)
}
fn oracle(
    g: &G,
    paths: &[TokenPath],
    quote: u128,
    exact_out: bool,
) -> Option<(u128, Vec<String>, usize)> {
    paths
        .iter()
        .filter_map(|path| {
            let mut value = quote;
            let mut ids = Vec::new();
            if exact_out {
                for pair in path.tokens.windows(2).rev() {
                    let (next, index) = best_out(g, pair[0], pair[1], value)?;
                    value = next;
                    ids.push(format!("0x{:040x}", index + 1000));
                }
                ids.reverse();
            } else {
                for pair in path.tokens.windows(2) {
                    let (next, index) = best_in(g, pair[0], pair[1], value);
                    value = next;
                    ids.push(format!("0x{:040x}", index + 1000));
                }
            }
            Some((value, ids, path.tokens.len() - 1))
        })
        .min_by_key(|entry| {
            if exact_out {
                entry.0
            } else {
                u128::MAX - entry.0
            }
        })
}
#[rustfmt::skip]
fn full_pool_oracle(g: &G, quote: u128, exact_out: bool) -> Option<u128> {
    fn visit(g: &G, at: usize, depth: usize, used: u128, seen: u128, path: &mut Vec<(usize, bool)>, quote: u128, out_mode: bool, best: &mut Option<u128>) {
        if at == 3 && !path.is_empty() {
            let value = if out_mode { path.iter().rev().try_fold(quote, |v, &(i, f)| { let p = g.pools[i]; if f { v2_input(p.ra, p.rb, v) } else { v2_input(p.rb, p.ra, v) } }) }
            else { Some(path.iter().fold(quote, |v, &(i, f)| { let p = g.pools[i]; if f { v2_out(p.ra, p.rb, v) } else { v2_out(p.rb, p.ra, v) } })) };
            if let Some(value) = value { if best.is_none_or(|old| if out_mode { value < old } else { value > old }) { *best = Some(value); } }
            return;
        }
        if depth == 3 { return; }
        for (i, p) in g.pools.iter().enumerate() {
            if used & (1u128 << i) != 0 { continue; }
            let (next, forward) = if p.a == at { (p.b, true) } else if p.b == at { (p.a, false) } else { continue };
            if seen & (1u128 << next) != 0 { continue; }
            path.push((i, forward)); visit(g, next, depth + 1, used | (1u128 << i), seen | (1u128 << next), path, quote, out_mode, best); path.pop();
        }
    }
    let mut best = None; visit(g, 0, 0, 0, 1, &mut Vec::new(), quote, exact_out, &mut best); best
}
fn edge_in(pools: &[Pool], edges: &[Edge], input_amount: u128) -> u128 {
    edges.iter().fold(input_amount, |value, edge| {
        let pool = pools
            .iter()
            .find(|pool| pool.pool_id == edge.pool_id)
            .unwrap();
        let (reserve_in, reserve_out) = if edge.zero_for_one {
            (units(&pool.reserve0), units(&pool.reserve1))
        } else {
            (units(&pool.reserve1), units(&pool.reserve0))
        };
        v2_out(reserve_in, reserve_out, value)
    })
}
fn edge_out(pools: &[Pool], edges: &[Edge], output_amount: u128) -> Option<u128> {
    edges.iter().rev().try_fold(output_amount, |value, edge| {
        let pool = pools
            .iter()
            .find(|pool| pool.pool_id == edge.pool_id)
            .unwrap();
        let (reserve_in, reserve_out) = if edge.zero_for_one {
            (units(&pool.reserve0), units(&pool.reserve1))
        } else {
            (units(&pool.reserve1), units(&pool.reserve0))
        };
        v2_input(reserve_in, reserve_out, value)
    })
}
#[rustfmt::skip]
fn run(graph: &Graph, pools: &[Pool], case: Case, exact_out_mode: bool, quote: u128) -> Diag {
    let start = Instant::now();
    let execution = SearchExecution { max_pools_per_hop: case.max_pools_per_hop, control: None, funds: None };
    if exact_out_mode {
        match exact_out::search(
            graph,
            pools,
            &token(0),
            &token(3),
            &amount(quote),
            case.budget,
            execution,
        ) {
            Ok(result) => Diag { candidates: result.candidates.into_iter().map(|candidate| { let value = units(&candidate.amount_in); assert_eq!(value, edge_out(pools, &candidate.edges, units(candidate.output_target())).unwrap()); (value, candidate.edges.into_iter().map(|edge| edge.pool_id).collect()) }).collect(), budget_exhausted: result.budget_exhausted, dropped_labels: result.dropped_labels, pool_limit_hit: result.pool_limit_hit, expansions: result.expansions, candidate_limit_dropped: result.candidate_limit_dropped, search_work_limit_hit: result.search_work_limit_hit, traversal_limit_hit: result.traversal_limit_hit, refinement_deadline: result.refinement_deadline_hit, elapsed_ms: start.elapsed().as_millis() },
            Err(error) if error.0 == "BUDGET_EXHAUSTED" => Diag {
                budget_exhausted: true,
                elapsed_ms: start.elapsed().as_millis(),
                ..Default::default()
            },
            Err(error) => panic!("exact-out search error {}", error.0),
        }
    } else {
        match search_with_refinement_cutoff(
            graph,
            pools,
            (&token(0), &token(3)),
            &amount(quote),
            case.budget,
            execution,
            Instant::now() + Duration::from_secs(60),
        ) {
            Ok(result) => Diag { candidates: result.candidates.into_iter().map(|candidate| { let value = units(&candidate.amount_out); assert_eq!(value, edge_in(pools, &candidate.edges, quote)); (value, candidate.edges.into_iter().map(|edge| edge.pool_id).collect()) }).collect(), budget_exhausted: result.budget_exhausted, dropped_labels: result.dropped_labels, pool_limit_hit: result.pool_limit_hit, expansions: result.expansions, candidate_limit_dropped: result.candidate_limit_dropped, search_work_limit_hit: result.search_work_limit_hit, traversal_limit_hit: result.traversal_limit_hit, refinement_deadline: result.refinement_deadline_hit, elapsed_ms: start.elapsed().as_millis() },
            Err(error) if error.0 == "BUDGET_EXHAUSTED" => Diag {
                budget_exhausted: true,
                elapsed_ms: start.elapsed().as_millis(),
                ..Default::default()
            },
            Err(error) => panic!("exact-in search error {}", error.0),
        }
    }
}
fn measure(fixture: &Fixture, case: Case, exact_out_mode: bool, quote: u128) -> Sample {
    let (best, _, _) = oracle(&fixture.g, &fixture.paths, quote, exact_out_mode).unwrap();
    let diag = run(&fixture.graph, &fixture.pools, case, exact_out_mode, quote);
    for (value, _) in &diag.candidates {
        if exact_out_mode {
            assert!(
                *value >= best,
                "candidate beats independent exact-out optimum"
            );
        } else {
            assert!(
                *value <= best,
                "candidate beats independent exact-in optimum"
            );
        }
    }
    let hit = diag.candidates.iter().any(|(value, _)| *value == best);
    let clipped = diag.budget_exhausted
        || diag.dropped_labels > 0
        || diag.pool_limit_hit
        || diag.candidate_limit_dropped > 0
        || diag.expansions >= case.budget.max_expansions
        || diag.search_work_limit_hit
        || diag.traversal_limit_hit
        || diag.refinement_deadline;
    if !clipped {
        assert!(hit, "uncropped search lost independent optimum");
    }
    assert!(
        !diag.refinement_deadline,
        "refinement deadline must be false"
    );
    let gap = diag
        .candidates
        .iter()
        .map(|(value, _)| {
            if exact_out_mode {
                value.saturating_sub(best)
            } else {
                best.saturating_sub(*value)
            }
        })
        .min()
        .unwrap_or(1_000_000);
    Sample {
        exact_out: exact_out_mode,
        hit,
        gap_ppm: gap.saturating_mul(1_000_000) / best.max(1),
        expansions: diag.expansions,
        expansion_limit_hit: diag.expansions >= case.budget.max_expansions,
        elapsed_ms: diag.elapsed_ms,
        bucket: fixture.bucket,
    }
}
fn fixture(g: G) -> Fixture {
    assert!((20..=110).contains(&g.pools.len()));
    let bucket = if g.max_group <= 4 {
        4
    } else if g.max_group <= 8 {
        8
    } else if g.max_group <= 16 {
        16
    } else {
        32
    };
    let pools = g
        .pools
        .iter()
        .enumerate()
        .map(|(index, value)| pool(index, *value))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let paths = token_paths(&g, 0, 3);
    Fixture {
        g,
        pools,
        graph,
        paths,
        bucket,
    }
}
fn build_fixtures(per_bucket: usize, dense: bool) -> Vec<Fixture> {
    BUCKETS
        .iter()
        .enumerate()
        .flat_map(|(bucket_index, &target)| {
            (0..per_bucket).map(move |index| {
                let ordinal = bucket_index * per_bucket + index;
                let tokens = 8 + ordinal % 5;
                fixture(make_graph(
                    0x9e3779b97f4a7c15u64.wrapping_add(ordinal as u64 * 0x9e37),
                    tokens,
                    target,
                    dense,
                ))
            })
        })
        .collect()
}
fn small_fixtures() -> Vec<Fixture> {
    (0..10)
        .map(|index| {
            fixture(make_graph(
                0x1234_5678_9abc_def0u64 + index as u64 * 0x1_0001,
                8 + index % 5,
                4,
                false,
            ))
        })
        .collect()
}
fn quote(fixture: &Fixture, fraction: u128) -> u128 {
    (fixture
        .g
        .pools
        .iter()
        .map(|pool| pool.ra.min(pool.rb))
        .min()
        .unwrap()
        / 1000
        * fraction)
        .max(1)
}
fn assert_full_pool_oracle() {
    let fixtures = small_fixtures();
    let mut structures = BTreeSet::new();
    for fixture in &fixtures {
        structures.insert(format!("{:?}", fixture.g.pools));
        for fraction in QUOTES {
            let q = quote(fixture, fraction);
            for exact_out_mode in [false, true] {
                assert_eq!(
                    full_pool_oracle(&fixture.g, q, exact_out_mode),
                    Some(
                        oracle(&fixture.g, &fixture.paths, q, exact_out_mode)
                            .unwrap()
                            .0
                    )
                );
            }
        }
    }
    assert_eq!(structures.len(), 10);
}
fn cases() -> [Case; 5] {
    [
        Case {
            name: "default",
            budget: DEFAULT,
            max_pools_per_hop: None,
        },
        Case {
            name: "pools4",
            budget: DEFAULT,
            max_pools_per_hop: Some(4),
        },
        Case {
            name: "pools8",
            budget: DEFAULT,
            max_pools_per_hop: Some(8),
        },
        Case {
            name: "expansions4000",
            budget: Budget {
                max_expansions: 4000,
                ..DEFAULT
            },
            max_pools_per_hop: None,
        },
        Case {
            name: "expansions10000",
            budget: Budget {
                max_expansions: 10000,
                ..DEFAULT
            },
            max_pools_per_hop: None,
        },
    ]
}
fn run_case(fixtures: &[Fixture], case: Case) -> Vec<Sample> {
    let workers = fixtures.len().clamp(1, 4);
    let chunk_size = fixtures.len().div_ceil(workers);
    std::thread::scope(|scope| {
        fixtures
            .chunks(chunk_size)
            .map(|chunk| {
                scope.spawn(move || {
                    chunk
                        .iter()
                        .flat_map(|fixture| {
                            QUOTES.into_iter().flat_map(move |fraction| {
                                [false, true].into_iter().map(move |exact_out_mode| {
                                    measure(fixture, case, exact_out_mode, quote(fixture, fraction))
                                })
                            })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .flat_map(|handle| handle.join().unwrap())
            .collect()
    })
}
fn percentile(values: &mut [u128], percentile: usize) -> u128 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let rank = values
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .clamp(1, values.len());
    values[rank - 1]
}
fn print_stats(case: Case, samples: &[Sample]) {
    for exact_out_mode in [false, true] {
        for bucket in BUCKETS {
            let rows = samples
                .iter()
                .filter(|sample| sample.exact_out == exact_out_mode && sample.bucket == bucket)
                .collect::<Vec<_>>();
            if rows.is_empty() {
                continue;
            }
            let mut gaps = rows.iter().map(|sample| sample.gap_ppm).collect::<Vec<_>>();
            let miss = rows.iter().filter(|sample| !sample.hit).count();
            let expansion_limit_hits = rows
                .iter()
                .filter(|sample| sample.expansion_limit_hit)
                .count();
            let average_expansions = rows.iter().map(|sample| sample.expansions).sum::<usize>()
                as f64
                / rows.len() as f64;
            let average_ms = rows.iter().map(|sample| sample.elapsed_ms).sum::<u128>() as f64
                / rows.len() as f64;
            println!("budget={},type={},bucket={},samples={},miss_rate={:.4},median_ppm={},p95_ppm={},max_ppm={},expansion_limit_ratio={:.4},avg_expansions={:.1},avg_ms={:.1}",
                case.name, if exact_out_mode { "exact-out" } else { "exact-in" }, bucket, rows.len(),
                miss as f64 / rows.len() as f64, percentile(&mut gaps, 50), percentile(&mut gaps, 95), gaps.iter().copied().max().unwrap_or(0),
                expansion_limit_hits as f64 / rows.len() as f64, average_expansions, average_ms);
        }
    }
}
#[test]
fn candidate_recall_default() {
    assert_full_pool_oracle();
    let fixtures = build_fixtures(20, false);
    let mut structures = BTreeSet::new();
    for fixture in &fixtures {
        structures.insert(format!("{:?}", fixture.g.pools));
        assert!(fixture.paths.iter().any(|path| path.tokens.len() == 2));
        assert!(fixture.paths.iter().any(|path| path.tokens.len() == 3));
        assert!(fixture.paths.iter().any(|path| path.tokens.len() == 4));
    }
    assert_eq!(structures.len(), fixtures.len());
    let samples = run_case(&fixtures, cases()[0]);
    for bucket in BUCKETS {
        let rows = samples
            .iter()
            .filter(|sample| sample.bucket == bucket)
            .collect::<Vec<_>>();
        assert_eq!(rows.len(), 20 * QUOTES.len() * 2);
        for exact_out_mode in [false, true] {
            let typed = rows
                .iter()
                .filter(|sample| sample.exact_out == exact_out_mode)
                .collect::<Vec<_>>();
            let misses = typed.iter().filter(|sample| !sample.hit).count();
            let rate = misses as f64 / typed.len() as f64;
            if bucket <= 16 {
                assert_eq!(misses, 0, "unexpected miss rate in bucket {bucket}");
            } else if exact_out_mode {
                assert!(rate <= 0.30, "exact-out bucket 32 miss rate {rate:.3}");
            } else {
                assert!(rate <= 0.20, "exact-in bucket 32 miss rate {rate:.3}");
            }
        }
    }
    assert!(samples.iter().all(|sample| sample.gap_ppm <= 1_000_000));
    println!(
        "candidate_recall_default graphs={} samples={} buckets=20 each",
        fixtures.len(),
        samples.len()
    );
}
#[test]
#[ignore]
fn candidate_recall_full_statistics() {
    assert_full_pool_oracle();
    let fixtures = build_fixtures(75, true);
    for case in cases() {
        print_stats(case, &run_case(&fixtures, case));
    }
}
#[test]
fn minimal_default_budget_loss() {
    let rows = (0..31)
        .map(|i| (0, 1, 700000 + i * 9000, 900000 + i * 13000))
        .chain([
            (1, 3, 1050000, 1000000),
            (3, 4, 700000, 1100000),
            (1, 4, 458974, 2340501),
        ])
        .collect::<Vec<_>>();
    let g = G {
        pools: rows
            .into_iter()
            .map(|(a, b, ra, rb)| P { a, b, ra, rb })
            .collect(),
        max_group: 33,
    };
    let pools = g
        .pools
        .iter()
        .enumerate()
        .map(|(index, value)| pool(index, *value))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let best = oracle(&g, &token_paths(&g, 0, 3), 267, false).unwrap().0;
    let diag = run(
        &graph,
        &pools,
        Case {
            name: "default",
            budget: DEFAULT,
            max_pools_per_hop: None,
        },
        false,
        267,
    );
    let current = diag
        .candidates
        .iter()
        .map(|entry| entry.0)
        .max()
        .unwrap_or(0);
    assert_eq!(best, 1135);
    assert!((335..=best).contains(&current));
    assert!(!diag.refinement_deadline);
}

#[test]
fn supplement_prices_all_parallel_pools_before_appending() {
    let mut rows = Vec::new();
    for index in 0..8 {
        // The highest-id pool is the only materially better single-hop quote.
        let reserve_out = if index == 7 { 1_300_000 } else { 900_000 };
        rows.push(P { a: 0, b: 1, ra: 1_000_000, rb: reserve_out });
    }
    rows.push(P { a: 1, b: 3, ra: 1_000_000, rb: 1_200_000 });
    let pools = rows
        .iter()
        .enumerate()
        .map(|(index, value)| pool(index, *value))
        .collect::<Vec<_>>();
    let graph = Graph::build(&pools).unwrap();
    let result = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1000),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(result.supplement.ran);
    assert!(result.supplement.prices >= 8, "all parallel pools must be priced: {:?}", result.supplement);
    assert!(result.supplement.added > 0);
    assert_eq!(result.candidates[0].edges[0].pool_id, format!("0x{:040x}", 1007));
}

fn random_parallel_fixture(mut state: u64, tokens: usize) -> G {
    let mut pools = Vec::new();
    for a in 0..tokens {
        for b in a + 1..tokens {
            let count = 8 + (recall::next(&mut state) as usize % 25);
            for _ in 0..count {
                let scale = 10u128.pow(5 + (recall::next(&mut state) as usize % 3) as u32);
                let reserve_in = scale * (900 + (recall::next(&mut state) as u128 % 201));
                let ratio = 9700 + (recall::next(&mut state) as u128 % 601);
                let reserve_out = reserve_in * ratio / 10_000;
                pools.push(P { a, b, ra: reserve_in, rb: reserve_out });
            }
        }
    }
    G { pools, max_group: 32 }
}

#[test]
fn supplement_random_parallel_pool_recall() {
    let mut samples = 0usize;
    let mut misses = 0usize;
    let mut gap_ppm = 0u128;
    for (fixture_index, tokens) in (4..=7).enumerate() {
        let g = random_parallel_fixture(
            0x1234_5678_9abc_def0u64.wrapping_add(fixture_index as u64 * 0x9e37),
            tokens,
        );
        let pools = g.pools.iter().enumerate().map(|(index, value)| pool(index, *value)).collect::<Vec<_>>();
        let graph = Graph::build(&pools).unwrap();
        let fixture = Fixture { paths: token_paths(&g, 0, 3), g, pools, graph, bucket: 32 };
        let pools = &fixture.pools;
        let graph = &fixture.graph;
        for quote in [100u128, 1_000, 10_000] {
            for exact_out_mode in [false, true] {
                samples += 1;
                let best = oracle(&fixture.g, &fixture.paths, quote, exact_out_mode).unwrap().0;
                if exact_out_mode {
                    let result = exact_out::search(
                        graph,
                        pools,
                        &token(0),
                        &token(3),
                        &amount(quote),
                        Budget { split_parts: 20, max_hops: 3, max_candidates: 32, max_expansions: 1 },
                        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
                    )
                    .unwrap();
                    assert!(!result.supplement.price_limit_hit, "random parallel exact-out hit price cap: {:?}", result.supplement);
                    let gap = result.candidates.iter().map(|candidate| {
                        units(&candidate.amount_in).saturating_sub(best)
                    }).min().unwrap_or(best);
                    if gap != 0 { misses += 1; }
                    gap_ppm = gap_ppm.max(gap.saturating_mul(1_000_000) / best.max(1));
                } else {
                    let result = search_with_refinement_cutoff(
                        graph,
                        pools,
                        (&token(0), &token(3)),
                        &amount(quote),
                        Budget { split_parts: 20, max_hops: 3, max_candidates: 32, max_expansions: 1 },
                        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
                        Instant::now() + Duration::from_secs(10),
                    )
                    .unwrap();
                    assert!(!result.supplement.price_limit_hit, "random parallel exact-in hit price cap: {:?}", result.supplement);
                    let gap = result.candidates.iter().map(|candidate| {
                        best.saturating_sub(units(&candidate.amount_out))
                    }).min().unwrap_or(best);
                    if gap != 0 { misses += 1; }
                    gap_ppm = gap_ppm.max(gap.saturating_mul(1_000_000) / best.max(1));
                }
            }
        }
    }
    println!("random_parallel samples={samples} misses={misses} max_gap_ppm={gap_ppm}");
    assert!(misses * 100 <= samples * 2, "random parallel miss rate {} / {}", misses, samples);
    assert!(gap_ppm <= 10_000, "random parallel max gap {} ppm", gap_ppm);
}

fn direct_parallel_pools(count: usize) -> Vec<Pool> {
    (0..count)
        .map(|index| {
            pool(
                index,
                P {
                    a: 0,
                    b: 3,
                    ra: 1_000_000,
                    rb: 1_000_000 + index as u128,
                },
            )
        })
        .collect()
}

fn truncated_two_hop(max_hops: usize, max_pools_per_hop: Option<usize>) -> xone_routing::SearchResult {
    let pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let graph = Graph::build(&pools).unwrap();
    search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget {
            split_parts: 1,
            max_hops,
            max_candidates: 1,
            max_expansions: 1,
        },
        SearchExecution {
            max_pools_per_hop,
            control: None,
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap()
}

#[test]
fn supplement_boundary_hop_limits_and_truncation_gates() {
    assert!(!truncated_two_hop(1, None).supplement.ran);
    let two_hop = truncated_two_hop(2, None);
    assert!(two_hop.supplement.ran);
    assert!(two_hop.supplement.added > 0);
    assert!(truncated_two_hop(3, None).supplement.ran);
    assert!(truncated_two_hop(4, None).supplement.ran);
    assert!(!truncated_two_hop(3, Some(1)).supplement.ran);

    let pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let graph = Graph::build(&pools).unwrap();
    let result = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 3, max_candidates: 32, max_expansions: 10_000 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(!result.supplement.ran);
    assert_eq!(result.supplement.added, 0);
}

#[test]
fn supplement_exact_out_rescues_empty_truncated_primary() {
    let pools = vec![
        pool(0, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(1, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let graph = Graph::build(&pools).unwrap();
    let result = exact_out::search(
        &graph, &pools, &token(0), &token(3), &amount(1_000),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    );
    let result = result.unwrap();
    assert!(result.supplement.ran);
    assert_eq!(result.supplement.added, 1);
    assert_eq!(result.candidates.len(), 1);
}

#[test]
fn supplement_does_not_append_a_replayed_route_worse_than_primary() {
    let mut pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 1_300_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_000_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_000_000 }),
    ];
    pools[0].protocol = "fixture-cpmm".into();
    pools[0].adapter_version = "fixture-cpmm/1".into();
    pools[0].v2 = None;
    for pool in &mut pools[1..] {
        pool.protocol = "fixture-cpmm".into();
        pool.adapter_version = "fixture-cpmm/1".into();
        pool.v2 = None;
    }
    let graph = Graph::build(&pools).unwrap();
    let result = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(result.supplement.ran);
    assert!(result.supplement.verifications > 0);
    assert_eq!(result.supplement.added, 0);
    assert_eq!(result.candidates.len(), 1);
}

#[test]
fn supplement_does_not_append_an_existing_route_again() {
    let mut direct = pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 1_300_000 });
    direct.protocol = "fixture-cpmm".into();
    direct.adapter_version = "fixture-cpmm/1".into();
    direct.v2 = None;
    let mut worse = pool(1, P { a: 0, b: 3, ra: 1_000_000, rb: 1_100_000 });
    worse.protocol = "fixture-cpmm".into();
    worse.adapter_version = "fixture-cpmm/1".into();
    worse.v2 = None;
    let pools = vec![direct, worse];
    let graph = Graph::build(&pools).unwrap();
    let result = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 2, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10),
    )
    .unwrap();
    assert!(result.supplement.ran);
    assert_eq!(result.supplement.verifications, 1, "only the route the primary did not return");
    assert_eq!(result.supplement.added, 0);
    assert_eq!(result.candidates.len(), 1);
}

#[test]
fn supplement_cutoff_expired_can_borrow_hard_deadline_time() {
    let pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let graph = Graph::build(&pools).unwrap();
    let cancelled = AtomicBool::new(false);
    let execution = SearchExecution {
        max_pools_per_hop: None,
        control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() + Duration::from_secs(10) }),
        funds: None,
    };
    let exact_in = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: execution.control, funds: None },
        Instant::now() - Duration::from_secs(1),
    )
    .unwrap();
    assert!(exact_in.supplement.ran);
    assert!(!exact_in.supplement.deadline_hit);
    assert!(exact_in.supplement.added > 0);

    let exact_out = exact_out::search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        (&amount(1_000), &amount(10_000)),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
        SearchExecution { max_pools_per_hop: None, control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() + Duration::from_secs(10) }), funds: None },
        Instant::now() - Duration::from_secs(1),
    )
    .unwrap();
    assert!(exact_out.supplement.ran);
    assert!(!exact_out.supplement.deadline_hit);
    assert!(exact_out.supplement.added > 0);
}

#[test]
fn supplement_excluded_pool_is_never_in_a_successful_route() {
    let pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let excluded = pools[1].clone();
    let graph = Graph::build(&pools).unwrap();
    let exclude = |pool: &Pool| (pool.pool_id == excluded.pool_id).then_some("TEST_EXCLUDED");
    let budget = Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 };
    let execution = SearchExecution { max_pools_per_hop: None, control: None, funds: None };
    let exact_in = search_with_refinement_cutoff_and_exclusions(
        &graph, &pools, (&token(0), &token(3)), &amount(1_000), budget, execution,
        Instant::now() + Duration::from_secs(10), exclude,
    ).unwrap();
    assert!(exact_in.candidates.iter().all(|quote| quote.edges.iter().all(|edge| edge.pool_id != excluded.pool_id)));
    let exact_out = exact_out::search_with_refinement_cutoff_and_exclusions(
        &graph, &pools, (&token(0), &token(3)), (&amount(1_000), &amount(10_000)), budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10), exclude,
    ).unwrap();
    assert!(exact_out.candidates.iter().all(|quote| quote.edges.iter().all(|edge| edge.pool_id != excluded.pool_id)));
}

fn candidate_signature_in(result: &xone_routing::SearchResult) -> Vec<(String, Vec<String>)> {
    result.candidates.iter().map(|quote| (
        quote.amount_out.to_string(),
        quote.edges.iter().map(|edge| edge.pool_id.clone()).collect(),
    )).collect()
}

fn candidate_signature_out(result: &exact_out::ExactOutSearchResult) -> Vec<(String, Vec<String>)> {
    result.candidates.iter().map(|quote| (
        quote.amount_in.to_string(),
        quote.edges.iter().map(|edge| edge.pool_id.clone()).collect(),
    )).collect()
}

#[test]
fn supplement_price_cap_is_order_independent_for_parallel_hub_exact_in_and_out() {
    let mut pools = vec![pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 })];
    for index in 0..3_000 {
        pools.push(pool(1 + index, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 + index as u128 * 100 }));
    }
    for index in 0..3_000 {
        pools.push(pool(3_001 + index, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 + index as u128 * 100 }));
    }
    let mut reversed = pools.clone();
    reversed.reverse();
    let mut shuffled = pools.clone();
    shuffled.rotate_left(997);
    let run_in = |rows: &[Pool]| {
        let graph = Graph::build(rows).unwrap();
        search_with_refinement_cutoff(
            &graph, rows, (&token(0), &token(3)), &amount(100_000),
            Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
            Instant::now() + Duration::from_secs(20),
        ).unwrap()
    };
    let run_out = |rows: &[Pool]| {
        let graph = Graph::build(rows).unwrap();
        exact_out::search(
            &graph, rows, &token(0), &token(3), &amount(100_000),
            Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        ).unwrap()
    };
    let in_a = run_in(&pools);
    let in_b = run_in(&reversed);
    let in_c = run_in(&shuffled);
    assert!(in_a.supplement.price_limit_hit);
    assert_eq!(candidate_signature_in(&in_a), candidate_signature_in(&in_b));
    assert_eq!(candidate_signature_in(&in_a), candidate_signature_in(&in_c));
    assert_eq!(in_a.supplement, in_b.supplement);
    assert_eq!(in_a.supplement, in_c.supplement);

    let out_a = run_out(&pools);
    let out_b = run_out(&reversed);
    let out_c = run_out(&shuffled);
    assert!(out_a.supplement.price_limit_hit);
    assert_eq!(candidate_signature_out(&out_a), candidate_signature_out(&out_b));
    assert_eq!(candidate_signature_out(&out_a), candidate_signature_out(&out_c));
    assert_eq!(out_a.supplement, out_b.supplement);
    assert_eq!(out_a.supplement, out_c.supplement);
}

#[test]
fn supplement_price_cap_accounts_for_prior_layers() {
    let mut pools = Vec::new();
    for index in 0..1_000 {
        pools.push(pool(index, P { a: 0, b: 1, ra: 1_000_000, rb: 1_010_000 + index as u128 }));
    }
    for index in 0..1_000 {
        pools.push(pool(1_000 + index, P { a: 1, b: 2, ra: 1_000_000, rb: 1_010_000 + index as u128 }));
    }
    for index in 0..3_000 {
        pools.push(pool(2_000 + index, P { a: 2, b: 3, ra: 1_000_000, rb: 1_010_000 + index as u128 }));
    }
    let mut reversed = pools.clone();
    reversed.reverse();
    let run = |rows: &[Pool]| {
        let graph = Graph::build(rows).unwrap();
        search_with_refinement_cutoff(
            &graph, rows, (&token(0), &token(3)), &amount(100_000),
            Budget { split_parts: 1, max_hops: 3, max_candidates: 1, max_expansions: 1 },
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
            Instant::now() + Duration::from_secs(20),
        ).unwrap()
    };
    let first = run(&pools);
    let second = run(&reversed);
    assert!(first.supplement.price_limit_hit);
    assert_eq!(candidate_signature_in(&first), candidate_signature_in(&second));
    assert_eq!(first.supplement, second.supplement);
}

#[test]
fn supplement_keeps_the_primary_expansion_budget_intact() {
    let pools = direct_parallel_pools(4_096);
    let graph = Graph::build(&pools).unwrap();
    let result = search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 2, max_candidates: 32, max_expansions: 1_000 },
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(20),
    )
    .unwrap();
    assert_eq!(result.expansions, 1_000);
    assert!(result.supplement.ran);
}

#[test]
fn supplement_boundary_price_cap_exact_hit_and_one_less() {
    for count in [MAX_SUPPLEMENT_PRICES - 1, MAX_SUPPLEMENT_PRICES] {
        let pools = direct_parallel_pools(count);
        let graph = Graph::build(&pools).unwrap();
        let result = search_with_refinement_cutoff(
            &graph,
            &pools,
            (&token(0), &token(3)),
            &amount(1_000),
            Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 },
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
            Instant::now() + Duration::from_secs(20),
        )
        .unwrap();
        assert!(result.supplement.ran);
        assert_eq!(result.supplement.prices, count);
        assert_eq!(result.supplement.price_limit_hit, count == MAX_SUPPLEMENT_PRICES);
    }
}

#[test]
fn supplement_boundary_candidate_cap_shuffle_and_cancellation() {
    let pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(2, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
    ];
    let mut shuffled = pools.clone();
    shuffled.reverse();
    let search = |pools: &[Pool]| {
        let graph = Graph::build(pools).unwrap();
        search_with_refinement_cutoff(
            &graph,
            pools,
            (&token(0), &token(3)),
            &amount(1_000),
            Budget { split_parts: 1, max_hops: 3, max_candidates: 1, max_expansions: 1 },
            SearchExecution { max_pools_per_hop: None, control: None, funds: None },
            Instant::now() + Duration::from_secs(10),
        )
        .unwrap()
    };
    let first = search(&pools);
    let second = search(&shuffled);
    assert_eq!(first.supplement, second.supplement);
    let mut first_paths = first
        .candidates
        .iter()
        .skip(first.candidates.len() - first.supplement.added)
        .map(|quote| quote.edges.iter().map(|edge| edge.pool_id.clone()).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    let mut second_paths = second
        .candidates
        .iter()
        .skip(second.candidates.len() - second.supplement.added)
        .map(|quote| quote.edges.iter().map(|edge| edge.pool_id.clone()).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    first_paths.sort();
    second_paths.sort();
    assert_eq!(first_paths, second_paths);

    assert_eq!(first.candidates.main_candidates().len(), 1);
    assert!(first.supplement.added <= 4);

    let cancelled = AtomicBool::new(true);
    let graph = Graph::build(&pools).unwrap();
    let error = match search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 3, max_candidates: 1, max_expansions: 1 },
        SearchExecution {
            max_pools_per_hop: None,
            control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() + Duration::from_secs(10) }),
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    ) {
        Ok(_) => panic!("cancelled search unexpectedly succeeded"),
        Err(error) => error,
    };
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
    cancelled.store(false, Ordering::Relaxed);

    let graph = Graph::build(&pools).unwrap();
    let error = match search_with_refinement_cutoff(
        &graph,
        &pools,
        (&token(0), &token(3)),
        &amount(1_000),
        Budget { split_parts: 1, max_hops: 3, max_candidates: 1, max_expansions: 1 },
        SearchExecution {
            max_pools_per_hop: None,
            control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() - Duration::from_secs(1) }),
            funds: None,
        },
        Instant::now() + Duration::from_secs(10),
    ) {
        Ok(_) => panic!("expired hard deadline unexpectedly succeeded"),
        Err(error) => error,
    };
    assert_eq!(error.0, "BUDGET_EXHAUSTED");
}

#[test]
fn supplement_excluded_pools_do_not_consume_label_capacity() {
    let mut pools = vec![
        pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 }),
        pool(1, P { a: 1, b: 3, ra: 1_000_000, rb: 1_100_000 }),
        pool(2, P { a: 0, b: 1, ra: 1_000_000, rb: 1_050_000 }),
        pool(6, P { a: 1, b: 3, ra: 1_000_000, rb: 1_500_000 }),
        pool(7, P { a: 1, b: 3, ra: 1_000_000, rb: 1_500_000 }),
        pool(8, P { a: 1, b: 3, ra: 1_000_000, rb: 1_500_000 }),
    ];
    for id in 3..6 {
        pools.push(pool(id, P { a: 0, b: 1, ra: 1_000_000, rb: 1_500_000 }));
    }
    let bad = pools[3..].iter().map(|p| p.pool_id.clone()).collect::<Vec<_>>();
    let good = [pools[2].pool_id.clone(), pools[1].pool_id.clone()];
    let graph = Graph::build(&pools).unwrap();
    let exclude = |p: &Pool| bad.contains(&p.pool_id).then_some("TEST_EXCLUDED");
    let budget = Budget { split_parts: 1, max_hops: 2, max_candidates: 1, max_expansions: 1 };
    let sell = search_with_refinement_cutoff_and_exclusions(
        &graph, &pools, (&token(0), &token(3)), &amount(1_000), budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10), exclude,
    ).unwrap();
    assert_eq!(sell.supplement.added, 1, "{:?}", sell.supplement);
    assert_eq!(candidate_signature_in(&sell).last().unwrap().1, good);
    let buy = exact_out::search_with_refinement_cutoff_and_exclusions(
        &graph, &pools, (&token(0), &token(3)), (&amount(1_000), &amount(10_000)), budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(10), exclude,
    ).unwrap();
    assert_eq!(buy.supplement.added, 1, "{:?}", buy.supplement);
    assert_eq!(candidate_signature_out(&buy).last().unwrap().1, good);
}

// Each layer stays under the price cap unless `groups` crosses it for exactly
// one reason, so the two halves of the sort decision cannot mask each other.
fn assert_order_independent(groups: &[(usize, usize, usize)], max_hops: usize, exact_out_mode: bool) {
    let mut pools = vec![pool(0, P { a: 0, b: 3, ra: 1_000_000, rb: 900_000 })];
    for &(a, b, count) in groups {
        for index in 0..count {
            pools.push(pool(pools.len(), P { a, b, ra: 1_000_000, rb: 1_050_000 + index as u128 * 100 }));
        }
    }
    let mut reversed = pools.clone();
    reversed.reverse();
    let budget = Budget { split_parts: 1, max_hops, max_candidates: 1, max_expansions: 1 };
    let sell = |rows: &[Pool]| search_with_refinement_cutoff(
        &Graph::build(rows).unwrap(), rows, (&token(0), &token(3)), &amount(100_000), budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
        Instant::now() + Duration::from_secs(20),
    ).unwrap();
    let buy = |rows: &[Pool]| exact_out::search(
        &Graph::build(rows).unwrap(), rows, &token(0), &token(3), &amount(100_000), budget,
        SearchExecution { max_pools_per_hop: None, control: None, funds: None },
    ).unwrap();
    if exact_out_mode {
        let (a, b) = (buy(&pools), buy(&reversed));
        assert!(a.supplement.price_limit_hit && a.supplement.added > 0, "{:?}", a.supplement);
        assert_eq!(candidate_signature_out(&a), candidate_signature_out(&b));
        assert_eq!(a.supplement, b.supplement);
        return;
    }
    let (a, b) = (sell(&pools), sell(&reversed));
    assert!(a.supplement.price_limit_hit && a.supplement.added > 0, "{:?}", a.supplement);
    assert_eq!(candidate_signature_in(&a), candidate_signature_in(&b));
    assert_eq!(a.supplement, b.supplement);
}

#[test]
fn supplement_sort_decision_counts_every_label() {
    // 2 prior prices + 3,000 edges fit, but 2 labels x 3,000 edges do not.
    assert_order_independent(&[(0, 1, 2), (1, 3, 3_000)], 2, false);
    assert_order_independent(&[(0, 1, 3_000), (1, 3, 2)], 2, true);
}

#[test]
fn supplement_sort_decision_counts_prior_layer_prices() {
    // The last layer needs 3,000 prices, after 3,000 used by the first two.
    assert_order_independent(&[(0, 1, 1_000), (1, 2, 1_000), (2, 3, 1_500)], 3, false);
    assert_order_independent(&[(0, 1, 1_500), (1, 2, 1_000), (2, 3, 1_000)], 3, true);
}
