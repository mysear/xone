#![allow(clippy::too_many_arguments)]
use std::{
    collections::BTreeSet,
    time::{Duration, Instant},
};
use xone_domain::{v2_swap, Amount, Pool};
use xone_routing::{
    exact_out, search_with_refinement_cutoff, Budget, Edge, Graph, SearchExecution,
};
const FEE_NUM: u128 = 997;
const FEE_DEN: u128 = 1000;
#[rustfmt::skip]
const DEFAULT: Budget = Budget { split_parts: 20, max_hops: 3, max_candidates: 32, max_expansions: 1000 };
const BUCKETS: [usize; 4] = [4, 8, 16, 32];
const QUOTES: [u128; 3] = [1, 10, 100];
#[derive(Clone, Copy, Debug)]
struct P {
    a: usize,
    b: usize,
    ra: u128,
    rb: u128,
}
#[derive(Clone, Debug)]
struct G {
    pools: Vec<P>,
    max_group: usize,
}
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
fn token(index: usize) -> String {
    format!("0x{:040x}", index + 1)
}
fn amount(value: u128) -> Amount {
    value.to_string().parse().unwrap()
}
fn units(value: &Amount) -> u128 {
    value.to_string().parse().unwrap()
}
fn pool(id: usize, p: P) -> Pool {
    let (token0, token1) = (token(p.a), token(p.b));
    serde_json::from_value(serde_json::json!({
        "chain_key": "evm:31337", "pool_id": format!("0x{:040x}", id + 1000),
        "protocol": v2_swap::PROFILE, "adapter_version": v2_swap::ADAPTER,
        "token0": token0, "token1": token1, "reserve0": p.ra.to_string(),
        "reserve1": p.rb.to_string(), "fee_numerator": 3, "fee_denominator": 1000,
        "token_behavior": "standard",
        "v2": { "factory": "0x00000000000000000000000000000000000000fa",
            "code_sha256": v2_swap::PAIR_CODE_SHA256,
            "swap": { "raw_balance0": p.ra.to_string(), "raw_balance1": p.rb.to_string(),
                "block_timestamp_last": 999, "price0_cumulative_last": "0",
                "price1_cumulative_last": "0", "unlocked": true,
                "factory_code_sha256": v2_swap::FACTORY_CODE_SHA256,
                "bank_block_number": 1, "bank_block_hash": format!("0x{:064x}", 1),
                "bank_unix_timestamp": 1000 } }
    }))
    .unwrap()
}
fn next(state: &mut u64) -> u64 {
    *state = state
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    *state >> 33
}
fn reserve(state: &mut u64, skew: usize) -> (u128, u128) {
    let scale = 10u128.pow(4 + (next(state) as usize % 3) as u32);
    let mut reserve_in = scale * (80 + (next(state) as u128 % 41));
    let ratio = 95 + (next(state) as u128 % 11);
    let mut reserve_out = reserve_in * ratio / 100;
    if skew.is_multiple_of(10) {
        reserve_in /= 10;
        reserve_out /= 10;
    }
    (reserve_in, reserve_out)
}
fn add_group(
    pools: &mut Vec<P>,
    pairs: &mut BTreeSet<(usize, usize)>,
    max_group: &mut usize,
    state: &mut u64,
    a: usize,
    b: usize,
    requested: usize,
    skew: usize,
) {
    let count = requested.min(110usize.saturating_sub(pools.len()));
    let key = (a.min(b), a.max(b));
    if count == 0 || !pairs.insert(key) {
        return;
    }
    *max_group = (*max_group).max(count);
    for offset in 0..count {
        let (ra, rb) = reserve(state, skew + offset);
        let (a, b, ra, rb) = if a < b {
            (a, b, ra, rb)
        } else {
            (b, a, rb, ra)
        };
        pools.push(P { a, b, ra, rb });
    }
}
fn make_graph(seed: u64, tokens: usize, target_group: usize, dense: bool) -> G {
    let mut state = seed;
    let hubs = [1usize, 2, 4, 5];
    let core = [
        (0, 3),
        (0, hubs[0]),
        (hubs[0], 3),
        (hubs[0], hubs[1]),
        (hubs[1], 3),
    ];
    let mut pools = Vec::new();
    let mut pairs = BTreeSet::new();
    let mut max_group = 1;
    let big_count = 1 + (next(&mut state) as usize % 2);
    for _ in 0..big_count {
        let (a, b) = core[next(&mut state) as usize % core.len()];
        add_group(
            &mut pools,
            &mut pairs,
            &mut max_group,
            &mut state,
            a,
            b,
            target_group,
            0,
        );
    }
    for (index, &(a, b)) in core.iter().enumerate() {
        add_group(
            &mut pools,
            &mut pairs,
            &mut max_group,
            &mut state,
            a,
            b,
            1,
            index + 1,
        );
    }
    if dense {
        let degree_target = (tokens * 55).div_ceil(100);
        for &hub in &hubs[..2] {
            let mut targets = BTreeSet::new();
            targets.insert(0);
            targets.insert(3);
            while targets.len() < degree_target {
                let target = next(&mut state) as usize % tokens;
                if target != hub {
                    targets.insert(target);
                }
            }
            for target in targets {
                let skew = pools.len();
                add_group(
                    &mut pools,
                    &mut pairs,
                    &mut max_group,
                    &mut state,
                    hub,
                    target,
                    1,
                    skew,
                );
            }
        }
    }
    let fillers = [(6, 7), (4, 6), (5, 7), (tokens - 2, tokens - 1)];
    for &(a, b) in &fillers {
        if pools.len() >= 20 {
            break;
        }
        if a < tokens && b < tokens {
            let skew = pools.len();
            add_group(
                &mut pools,
                &mut pairs,
                &mut max_group,
                &mut state,
                a,
                b,
                4,
                skew,
            );
        }
    }
    for a in 4..tokens {
        for b in a + 1..tokens {
            if pools.len() >= 20 {
                break;
            }
            let skew = pools.len();
            add_group(
                &mut pools,
                &mut pairs,
                &mut max_group,
                &mut state,
                a,
                b,
                1,
                skew,
            );
        }
        if pools.len() >= 20 {
            break;
        }
    }
    G { pools, max_group }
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
