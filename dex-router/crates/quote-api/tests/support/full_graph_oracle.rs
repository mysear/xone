use super::{bound_v2_snapshot, call, json, Amount, Api, Body, Request, Snapshot, Value};

// A-B branches through C or D and joins at E. Reversing the pair changes
// the shared prefix into a shared suffix. All initial reserves are symmetric.
type Pair = (u8, u8, u64);
const PAIRS: [Pair; 5] = [
    (31, 32, 450),
    (32, 33, 300),
    (33, 35, 300),
    (32, 34, 250),
    (34, 35, 250),
];
type Path = Vec<(usize, bool)>;

fn address(n: u8) -> String {
    format!("0x{n:040x}")
}

fn enumerate(
    pairs: &[Pair],
    token: u8,
    target: u8,
    seen: &mut Vec<u8>,
    path: &mut Path,
    paths: &mut Vec<Path>,
) {
    if token == target {
        paths.push(path.clone());
        return;
    }
    if path.len() == 3 {
        return;
    }
    seen.push(token);
    for (i, &(a, b, _)) in pairs.iter().enumerate() {
        if a != token && b != token {
            continue;
        }
        let next = if token == a { b } else { a };
        if !seen.contains(&next) {
            path.push((i, token == a));
            enumerate(pairs, next, target, seen, path, paths);
            path.pop();
        }
    }
    seen.pop();
}

// Solve the pair invariant directly in atoms. Simple paths touch each pool
// once, so ExactOut can update in reverse within a path, never across paths.
fn fill(state: &mut [(u64, u64)], path: &Path, amount: u64, out: bool) -> Option<Vec<u64>> {
    assert!(amount > 0);
    let mut trace = vec![amount];
    for i in 0..path.len() {
        let (pool, zero) = path[if out { path.len() - 1 - i } else { i }];
        let (a, b) = &mut state[pool];
        let (x, y) = if zero { (a, b) } else { (b, a) };
        let specified = *trace.last().unwrap();
        // ExactOut specifies floor(input) + 1 even at exact divisibility.
        // ExactIn may deliver the last atom that preserves equality.
        let invariant = u128::from(*x) * 1000 * u128::from(*y);
        let adjusted = |sold: u64, bought: u64| {
            (u128::from(*x) * 1000 + u128::from(sold) * 997) * u128::from(*y - bought)
        };
        let (sold, bought) = if out {
            if specified >= *y {
                return None;
            }
            // Only the total source-token spend is capped. Intermediate
            // quantities can be larger, so bracket each leg independently.
            let mut high = 1_u64;
            while adjusted(high, specified) <= invariant {
                high = high.checked_mul(2).unwrap();
            }
            let mut low = 0;
            while high - low > 1 {
                let mid = low + (high - low) / 2;
                if adjusted(mid, specified) > invariant {
                    high = mid;
                } else {
                    low = mid;
                }
            }
            (high, specified)
        } else {
            (
                specified,
                (1..*y)
                    .rev()
                    .find(|&n| adjusted(specified, n) >= invariant)?,
            )
        };
        *x += sold;
        *y -= bought;
        trace.push(if out { sold } else { bought });
    }
    if out {
        trace.reverse();
    }
    Some(trace)
}

#[test]
fn exact_division_adds_an_atom_only_for_exact_out() {
    let path = vec![(0, true)];
    assert_eq!(fill(&mut [(997, 3)], &path, 1, true), Some(vec![501, 1]));
    assert_eq!(fill(&mut [(997, 3)], &path, 500, false), Some(vec![500, 1]));
}

#[test]
fn intermediate_exact_out_quantity_may_exceed_the_source_budget() {
    let trace = fill(
        &mut [(100, 3000), (1100, 2)],
        &vec![(0, true), (1, true)],
        1,
        true,
    )
    .unwrap();
    assert_eq!(trace, [59, 1104, 1]);
}

fn splits(
    paths: &[Path],
    remaining: u64,
    plan: &mut Vec<(usize, u64)>,
    visit: &mut impl FnMut(&[(usize, u64)]),
) {
    for i in 0..paths.len() {
        if plan.iter().any(|&(id, _)| id == i) {
            continue;
        }
        let minimum = if plan.len() + 1 == paths.len() {
            remaining
        } else {
            1
        };
        for amount in minimum..=remaining {
            plan.push((i, amount));
            if amount == remaining {
                visit(plan);
            } else {
                splits(paths, remaining - amount, plan, visit);
            }
            plan.pop();
        }
    }
}

type Plan = Vec<(usize, u64)>;

struct Oracle {
    best: u64,
    plan: Plan,
    single: Option<(u64, usize)>,
    count: u64,
}

fn exhaustive(initial: &[(u64, u64)], paths: &[Path], out: bool, total: u64) -> Oracle {
    let mut best = None;
    let mut winner = Vec::new();
    let mut single: Option<(u64, usize)> = None;
    let mut counts = vec![0; paths.len()];
    splits(paths, total, &mut Vec::new(), &mut |plan| {
        counts[plan.len() - 1] += 1;
        let mut state = initial.to_vec();
        let mut value = 0;
        for &(id, amount) in plan {
            let Some(trace) = fill(&mut state, &paths[id], amount, out) else {
                return;
            };
            value += if out {
                trace[0]
            } else {
                trace[trace.len() - 1]
            };
        }
        if out && value > 1000 {
            return;
        }
        let improves = |old| if out { value < old } else { value > old };
        if plan.len() == 1 && single.is_none_or(|(old, _)| improves(old)) {
            single = Some((value, plan[0].0));
        }
        if best.is_none_or(improves) {
            best = Some(value);
            winner.clear();
            winner.extend_from_slice(plan);
        }
    });
    // Ordered choices of k paths times C(total - 1, k - 1), before feasibility.
    if paths.len() == 2 {
        assert_eq!(counts, [2, 104]);
    } else {
        assert_eq!(counts, [3, 6 * (total - 1), 3 * (total - 1) * (total - 2)]);
    }
    Oracle {
        best: best.expect("no feasible ordered allocation"),
        plan: winner,
        single,
        count: counts.iter().sum(),
    }
}

fn atoms(value: &Value) -> u64 {
    value.as_str().unwrap().parse().unwrap()
}

fn replay(q: &Value, initial: &[(u64, u64)], paths: &[Path], out: bool, total: u64) -> u64 {
    let mut state = initial.to_vec();
    let (mut sold, mut bought) = (0, 0);
    let routes = q["routes"].as_array().unwrap();
    assert_eq!(
        q["routeSettlements"].as_array().unwrap().len(),
        routes.len()
    );
    let mut available = paths.to_vec();
    for (i, route) in routes.iter().enumerate() {
        let path = if out { route } else { &route["path"] };
        let edges = path["edges"].as_array().unwrap();
        let index = available
            .iter()
            .position(|p| {
                p.len() == edges.len()
                    && p.iter().zip(edges).all(|(&(id, zero), e)| {
                        e["pool_id"] == address(id as u8 + 1) && e["zero_for_one"] == zero
                    })
            })
            .expect("unexpected or repeated path");
        let amount = atoms(&route[if out { "amount_out" } else { "amount_in" }]);
        let trace = fill(&mut state, &available.remove(index), amount, out).unwrap();
        let received = *trace.last().unwrap();
        assert_eq!(atoms(&route["amount_in"]), trace[0]);
        assert_eq!(atoms(&route["amount_out"]), received);
        let settlement = &q["routeSettlements"][i];
        assert_eq!(settlement["routeIndex"], i);
        let expected = json!(trace.iter().map(u64::to_string).collect::<Vec<_>>());
        if out {
            assert_eq!(path["amounts"], expected);
            assert_eq!(settlement["hops"].as_array().unwrap().len(), edges.len());
            for (j, leg) in trace.windows(2).enumerate() {
                let hop = &settlement["hops"][j];
                assert_eq!(hop["poolId"], edges[j]["pool_id"]);
                assert_eq!(atoms(&hop["amountIn"]), leg[0]);
                assert_eq!(atoms(&hop["amountDelivered"]), leg[1]);
            }
        } else {
            assert_eq!(settlement["amounts"], expected);
        }
        sold += trace[0];
        bought += received;
    }
    assert_eq!(if out { bought } else { sold }, total);
    assert_eq!(atoms(&q["grossBuyAmount"]), bought);
    assert_eq!(
        atoms(
            &q[if out {
                "requiredSellAmount"
            } else {
                "consumedIn"
            }]
        ),
        sold
    );
    if out {
        sold
    } else {
        bought
    }
}

#[tokio::test]
async fn complete_diamond_exposes_candidate_loss_in_both_directions() {
    check_graph(
        &PAIRS,
        &[(1, 53), (2, 53)],
        "XONE_SMALL_GRAPH_OUTPUT",
        Mode::Fixed,
    )
    .await;
}

#[tokio::test]
async fn deferred_counterexample_publishes_the_full_evidence_scope() {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "deferred-scope-test-credential".into();
    config.config.api.quote_timeout_ms = 30000;
    config.config.routing.quote_ttl_ms = 60000;
    config.config.routing.max_hops = 3;
    config.config.routing.max_candidates = 64;
    config.config.routing.max_splits = 2;
    config.config.routing.split_parts = 8;
    config.config.routing.max_expansions = 10000;
    config.config.routing.max_allocation_evaluations = Some(10000);
    for (out, expected) in [(false, 11_u64), (true, 41_u64)] {
        let pairs = [
            (31, 32, 1),  // A/X
            (31, 33, 13), // A/Y
            (32, 33, 1),  // X/Y
            (32, 35, 16), // X/D
            (33, 35, 14), // Y/D
        ];
        let initial = if out {
            [(14, 5), (15, 11), (1, 19), (8, 17), (9, 10)]
        } else {
            [(1, 14), (13, 16), (1, 13), (16, 10), (14, 20)]
        };
        let api = Api::new(config.clone()).unwrap();
        api.replica.install_baseline(graph_snapshot(&pairs, &initial, "evm:31337")).unwrap();
        let (uri, request) = quote_request(31, 35, 8, out);
        let (quote, _) = timed_quote(&api, uri, &request).await;
        let amount = quote[if out { "requiredSellAmount" } else { "grossBuyAmount" }]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(amount, expected, "unexpected deferred counterexample result");
        let quality = &quote["quality"];
        assert_ne!(quality.get("objectiveBoundUnavailable"), Some(&json!("AMOUNT_MISMATCH")));
        assert!(quality["retainedAllocationScope"]["deferredPathCount"].as_u64().unwrap() > 0);
        let retained = quality["retainedAllocationPaths"].as_array().unwrap();
        assert_eq!(
            quality["retainedAllocationScope"]["pathCount"].as_u64().unwrap() as usize,
            retained.len()
        );
        assert!(quality["allocationSearch"]["unattemptedSingleRoutes"].as_u64().unwrap() <= 3);
        assert!(quality["candidateSearch"]["retainedPaths"].as_u64().unwrap() < retained.len() as u64);
        assert!(quote["routes"].as_array().unwrap().iter().all(|route| {
            let path = if out { &route["edges"] } else { &route["path"]["edges"] };
            retained.iter().any(|candidate| candidate == path)
        }));

        // Addressless requests take the estimate.rs entry point. They must
        // publish the same deferred evidence scope and ordered result.
        let mut estimate_request = request.clone();
        estimate_request["caller"] = json!("");
        estimate_request["recipient"] = json!("");
        let (estimate, _) = timed_quote(&api, uri, &estimate_request).await;
        let estimate_amount = estimate[if out { "requiredSellAmount" } else { "grossBuyAmount" }]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        assert_eq!(estimate_amount, expected);
        assert!(estimate["quality"]["retainedAllocationScope"]["deferredPathCount"]
            .as_u64()
            .unwrap() > 0);
    }
}

fn three_branches() -> Vec<Pair> {
    let mut pairs = PAIRS.to_vec();
    pairs.extend([(32, 36, 275), (35, 36, 275)]);
    pairs
}

#[tokio::test]
async fn three_branches_replay_each_shared_pool_update_in_both_directions() {
    check_graph(
        &three_branches(),
        &[(3, 53), (3, 32)],
        "XONE_THREE_GRAPH_OUTPUT",
        Mode::Fixed,
    )
    .await;
}

#[tokio::test]
#[ignore = "opt-in exhaustive three-branch integer sweep with XONE_THREE_SWEEP_MIN and XONE_THREE_SWEEP_MAX"]
async fn three_branch_integer_quality_sweep() {
    // 38 is the first total with more than 4096 ordered integer plans.
    let bound = |name: &str, default| {
        std::env::var_os(name)
            .map(|s| s.to_str().unwrap().parse::<u64>().unwrap())
            .unwrap_or(default)
    };
    let start = bound("XONE_THREE_SWEEP_MIN", 38);
    let end = bound("XONE_THREE_SWEEP_MAX", 80);
    assert!((38..=128).contains(&start) && (start..=128).contains(&end));
    let cases: Vec<_> = (start..=end).map(|total| (3, total)).collect();
    check_graph(
        &three_branches(),
        &cases,
        "XONE_THREE_SWEEP_OUTPUT",
        Mode::Sweep,
    )
    .await;
}

#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fixed,
    Sweep,
    Performance,
    Asymmetric,
    Load(usize),
}

#[path = "concurrent_graph.rs"]
mod concurrent_graph;

#[path = "reserved_slot.rs"]
mod reserved_slot;

const RELATIVE_PRICE: [(u64, u64); 7] = [
    (450, 468),
    (300, 346),
    (330, 292),
    (298, 240),
    (238, 280),
    (268, 307),
    (294, 282),
];

fn check_release_defaults() {
    assert!(!cfg!(debug_assertions), "use cargo test --release");
    // Read only the checked-in timing defaults, without resolving production secrets.
    let prod: Value =
        serde_json::from_slice(&std::fs::read("../../config/config-prod.yaml").unwrap()).unwrap();
    assert_eq!(prod["api"]["quote_timeout_ms"], 1500);
    assert_eq!(prod["routing"]["quote_ttl_ms"], 5000);
}

#[tokio::test]
#[ignore = "run in release mode without concurrent load, optionally set XONE_THREE_PERF_OUTPUT"]
async fn three_branch_release_performance() {
    check_release_defaults();
    let cases: Vec<_> = (38..=128).map(|total| (3, total)).collect();
    check_graph(
        &three_branches(),
        &cases,
        "XONE_THREE_PERF_OUTPUT",
        Mode::Performance,
    )
    .await;
}

#[tokio::test]
#[ignore = "run alone in release mode with XONE_ASYM_OUTPUT set to a new JSON file"]
async fn three_branch_asymmetric_release() {
    check_release_defaults();
    let output = std::env::var_os("XONE_ASYM_OUTPUT").expect("set XONE_ASYM_OUTPUT");
    measure_asymmetric(Mode::Asymmetric, output).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 16)]
#[ignore = "run alone in release mode with XONE_LOAD_WIDTH and a new XONE_LOAD_OUTPUT"]
async fn three_branch_concurrent_release() {
    check_release_defaults();
    let output = std::env::var_os("XONE_LOAD_OUTPUT").expect("set XONE_LOAD_OUTPUT");
    let width: usize = std::env::var("XONE_LOAD_WIDTH").unwrap().parse().unwrap();
    assert!(matches!(width, 1 | 4 | 8 | 15 | 16));
    measure_asymmetric(Mode::Load(width), output).await;
}

async fn measure_asymmetric(mode: Mode, output: std::ffi::OsString) {
    let pairs = three_branches();
    let cases = [38, 42, 47, 53, 64, 80, 96, 112, 128].map(|amount| (3, amount));
    // Initial reserves are in token0/token1 order; the last edge is
    // traversed backwards in the 31 -> 35 direction.
    let profiles = [
        ("relative_price", RELATIVE_PRICE),
        (
            "uneven_depth",
            [
                (550, 570),
                (130, 145),
                (153, 124),
                (315, 306),
                (320, 338),
                (630, 660),
                (615, 648),
            ],
        ),
        (
            "shared_bottleneck",
            [
                (245, 235),
                (730, 755),
                (745, 710),
                (675, 705),
                (695, 690),
                (830, 816),
                (840, 810),
            ],
        ),
    ];
    let mut rows = Vec::new();
    let mut groups = Vec::new();
    for (name, reserves) in profiles {
        let (snapshot, mut batch) = run_cases(&pairs, &reserves, &cases, mode, true).await;
        assert_eq!(batch.len(), cases.len() * 4);
        for row in &mut batch {
            row["profile"] = json!(name);
            if mode == Mode::Asymmetric && row["from"] == 35 && row["request"]["kind"] == "EXACT_OUT" {
                let expected = match (name, row["total"].as_u64().unwrap()) {
                    ("uneven_depth", 112) => Some("203"),
                    ("uneven_depth", 128) => Some("258"),
                    ("shared_bottleneck", 96) => Some("181"),
                    ("shared_bottleneck", 112) => Some("249"),
                    _ => None,
                };
                if let Some(sell) = expected {
                    assert_eq!(row["quote"]["quality"]["sharedSuffix"]["candidate"]["sellAmount"], sell);
                }
            }
        }
        let mut stats = distribution(&batch.iter().collect::<Vec<_>>());
        if let Mode::Load(width) = mode {
            concurrent_graph::summarize(&batch, width, &mut stats);
        }
        groups.push(json!({"profile":name,"snapshot":snapshot,"summary":stats}));
        rows.extend(batch);
    }
    let overall = distribution(&rows.iter().collect::<Vec<_>>());
    let single_ok = rows.iter().all(|r| {
        r["status"] == 200
            && (r["single"].is_null() || r["gain_vs_single_atoms"].as_i64().is_some_and(|n| n >= 0))
    });
    let passed = single_ok
        && overall["passed"] == true
        && groups.iter().all(|g| g["summary"]["passed"] == true);
    let mut summary = json!({
        "scope":"local sequential in-process FAST HTTP, asymmetric V2 reserves, fresh API per amount",
        "quote_timeout_ms":1500,"quote_ttl_ms":5000,"max_evaluations":1500,
        "single_baseline":"best feasible path, null if none within the source budget",
        "best_plan_format":"ordered [path index, specified amount] pairs, zero-based paths",
        "single_ok":single_ok,"overall":overall,"passed":passed
    });
    if let Mode::Load(width) = mode {
        summary["scope"] = json!("local in-process FAST HTTP, one API per reserve profile, synchronized waves, final wave may be partial");
        summary["width"] = json!(width);
        summary["quote_concurrency"] = json!(16);
        summary["total_window_ns"] = json!(groups
            .iter()
            .map(|g| g["summary"]["window_ns"].as_u64().unwrap())
            .sum::<u64>());
    }
    serde_json::to_writer(
        std::fs::File::create_new(output).unwrap(),
        &json!({"summary":summary,"profiles":groups,"rows":rows}),
    )
    .unwrap();
    println!("{summary}");
    assert!(
        single_ok,
        "quote worse than best feasible single path or HTTP failure"
    );
    assert!(passed, "{summary}");
}

fn quote_request(from: u8, to: u8, total: u64, out: bool) -> (&'static str, Value) {
    let mut req = json!({
        "chainKey":"evm:31337", "sellToken":address(from), "buyToken":address(to),
        "caller":address(51), "recipient":address(52), "verification":"FAST",
        "slippageBps":0, "constraints":{"maxHops":3}
    });
    let uri = if out {
        req["kind"] = json!("EXACT_OUT");
        req["buyAmount"] = json!(total.to_string());
        req["maxSellAmount"] = json!("1000");
        "/v1/quote-exact-out"
    } else {
        req["kind"] = json!("EXACT_IN");
        req["sellAmount"] = json!(total.to_string());
        "/v1/quote"
    };
    (uri, req)
}

fn http_request(api: &Api, uri: &str, req: &Value) -> Request<Body> {
    Request::post(uri)
        .header("authorization", format!("Bearer {}", api.config.token))
        .header("content-type", "application/json")
        .body(Body::from(req.to_string()))
        .unwrap()
}

async fn measure_http(api: &Api, uri: &str, req: &Value) -> (Value, u64, u16) {
    use super::{to_bytes, ServiceExt};
    let handler = api.handler();
    let request = http_request(api, uri, req);
    let start = std::time::Instant::now();
    let response = handler.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    let elapsed_ns = u64::try_from(start.elapsed().as_nanos()).unwrap();
    (serde_json::from_slice(&bytes).unwrap(), elapsed_ns, status)
}

fn performance_budget_ok(quality: &Value, flow: &str) -> bool {
    let Some(cut) = quality["sharedSearch"][flow]["branchTruncated"].as_bool() else {
        return false;
    };
    let reasons = if cut {
        json!(["SHARED_BRANCH_LIMIT"])
    } else {
        json!([])
    };
    let search = &quality["candidateSearch"];
    let allocation = &quality["allocationSearch"];
    quality["budgetExhausted"] == cut
        && quality["budgetReasons"] == reasons
        && search["retainedPaths"] == 3
        && search["candidateLimitDropped"] == 0
        && search["budgetExhausted"] == false
        && search["refinementDeadlineHit"] == false
        && allocation["maxEvaluations"] == 1500
        && allocation["evaluations"]
            .as_u64()
            .is_some_and(|n| n <= 1500)
        && allocation["exhaustiveWithinGrid"] == true
        && allocation["allocationLimitHit"] == false
        && allocation["refinementDeadlineHit"] == false
        && allocation["budgetExhausted"] == false
}

fn distribution(rows: &[&Value]) -> Value {
    let mut ns: Vec<_> = rows
        .iter()
        .map(|r| r["elapsed_ns"].as_u64().unwrap())
        .collect();
    ns.sort_unstable();
    let rank = |percent: usize| ns[(percent * ns.len()).div_ceil(100) - 1];
    let count = |predicate: fn(&Value) -> bool| rows.iter().filter(|r| predicate(r)).count();
    let misses = count(|r| r["status"] == 200 && r["actual"] != r["best"]);
    let errors = count(|r| r["status"] != 200);
    let budget_failures = count(|r| r["status"] == 200 && r["budget_ok"] != true);
    let timeouts = count(|r| {
        r["status"] == 504
            || r["status"] == 408
            || r["elapsed_ns"].as_u64().unwrap() > 1_500_000_000
    });
    json!({
        "count":rows.len(),"p50_ns":rank(50),"p95_ns":rank(95),"p99_ns":rank(99),
        "errors":errors,"timeouts":timeouts,"suboptimal":misses,
        "budget_failures":budget_failures,
        "budget_exhausted":count(|r| r["quote"]["quality"]["budgetExhausted"] == true),
        "passed":errors == 0 && timeouts == 0 && misses == 0 && budget_failures == 0 && rank(95) <= 200_000_000 && rank(99) <= 500_000_000
    })
}

fn performance_report(rows: &[Value]) -> Value {
    assert_eq!(rows.len(), 364);
    let overall = distribution(&rows.iter().collect::<Vec<_>>());
    let mut groups = Vec::new();
    for from in [31, 35] {
        for kind in ["EXACT_IN", "EXACT_OUT"] {
            let group: Vec<_> = rows
                .iter()
                .filter(|r| r["from"] == from && r["request"]["kind"] == kind)
                .collect();
            assert_eq!(group.len(), 91);
            for (amount, row) in (38..=128).zip(&group) {
                assert_eq!(row["total"], amount);
            }
            groups.push(json!({"from":from,"kind":kind,"summary":distribution(&group)}));
        }
    }
    let passed = overall["passed"] == true && groups.iter().all(|g| g["summary"]["passed"] == true);
    json!({"scope":"local sequential in-process FAST HTTP, seven fixed pools, fresh API per amount",
           "quote_timeout_ms":1500,"quote_ttl_ms":5000,"max_evaluations":1500,
           "overall":overall,"groups":groups,"passed":passed})
}

#[test]
fn latency_gate_uses_nearest_rank_and_keeps_failed_requests() {
    let mut rows: Vec<_> = (1..=100)
        .map(|n| json!({"status":200,"elapsed_ns":n * 1_000_000,"best":"2","actual":"2","budget_ok":true}))
        .collect();
    let summary = |rows: &[Value]| distribution(&rows.iter().collect::<Vec<_>>());
    let good = summary(&rows);
    assert_eq!(good["p50_ns"], 50_000_000);
    assert_eq!(good["p95_ns"], 95_000_000);
    assert_eq!(good["p99_ns"], 99_000_000);
    assert_eq!(good["passed"], true);
    rows[99]["actual"] = json!("1");
    rows[98]["status"] = json!(504);
    let failed = summary(&rows);
    assert_eq!(failed["errors"], 1);
    assert_eq!(failed["timeouts"], 1);
    assert_eq!(failed["suboptimal"], 1);
    assert_eq!(failed["passed"], false);
    for row in &mut rows[94..] {
        row["elapsed_ns"] = json!(200_000_001);
    }
    assert_eq!(summary(&rows)["p95_ns"], 200_000_001);
}

#[test]
fn unexpected_budget_reasons_fail_even_with_optimal_amounts() {
    let mut quality = json!({
        "sharedSearch":{"sharedPrefix":{"branchTruncated":true}},
        "budgetExhausted":true,"budgetReasons":["SHARED_BRANCH_LIMIT"],
        "candidateSearch":{"retainedPaths":3,"candidateLimitDropped":0,
            "budgetExhausted":false,"refinementDeadlineHit":false},
        "allocationSearch":{"maxEvaluations":1500,"evaluations":500,
            "exhaustiveWithinGrid":true,"allocationLimitHit":false,
            "budgetExhausted":false,"refinementDeadlineHit":false}
    });
    let summary = |quality: &Value| {
        distribution(&[&json!({
            "status":200,"elapsed_ns":10,"actual":"42","best":"42",
            "budget_ok":performance_budget_ok(quality,"sharedPrefix"),"quote":{"quality":quality}
        })])
    };
    assert_eq!(summary(&quality)["passed"], true);
    quality["budgetReasons"] = json!(["ALLOCATION_LIMIT", "SHARED_BRANCH_LIMIT"]);
    let report = summary(&quality);
    assert_eq!(report["budget_failures"], 1);
    assert_eq!(report["passed"], false);
    quality["budgetReasons"] = json!(["SHARED_BRANCH_LIMIT"]);
    for (key, value) in [
        ("exhaustiveWithinGrid", false),
        ("allocationLimitHit", true),
        ("refinementDeadlineHit", true),
    ] {
        quality["allocationSearch"][key] = json!(value);
        assert_eq!(summary(&quality)["passed"], false);
        quality["allocationSearch"][key] = json!(!value);
    }
}

async fn timed_quote(api: &Api, uri: &str, req: &Value) -> (Value, u128) {
    let body = Body::from(req.to_string());
    let start = std::time::Instant::now();
    let quote = call(api, Request::post(uri), body).await;
    (quote, start.elapsed().as_micros())
}

async fn check_graph(pairs: &[Pair], cases: &[(usize, u64)], variable: &str, mode: Mode) {
    let output = std::env::var_os(variable);
    let initial: Vec<_> = pairs.iter().map(|&(_, _, r)| (r, r)).collect();
    let (bank, records) = run_cases(pairs, &initial, cases, mode, output.is_some()).await;
    if mode == Mode::Performance {
        let report = performance_report(&records);
        println!("{report}");
        if let Some(path) = output {
            serde_json::to_writer(
                std::fs::File::create_new(path).unwrap(),
                &json!({"summary":report,"snapshot":bank,"rows":records}),
            )
            .unwrap();
        }
        assert_eq!(report["passed"], true, "{report}");
    } else if let Some(path) = output {
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &records).unwrap();
    }
}

fn graph_snapshot(pairs: &[Pair], initial: &[(u64, u64)], chain: &str) -> Snapshot {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    bank.reference.block.chain_key = chain.into();
    let template = bank.pools[0].clone();
    bank.pools = pairs
        .iter()
        .copied()
        .enumerate()
        .map(|(i, (a, b, _))| {
            let mut pool = template.clone();
            pool.chain_key = chain.into();
            pool.pool_id = address(i as u8 + 1);
            pool.token0 = address(a);
            pool.token1 = address(b);
            pool.reserve0 = Amount(initial[i].0.into());
            pool.reserve1 = Amount(initial[i].1.into());
            pool
        })
        .collect();
    bound_v2_snapshot::bind(&mut bank);
    bank
}

async fn run_cases(
    pairs: &[Pair],
    initial: &[(u64, u64)],
    cases: &[(usize, u64)],
    mode: Mode,
    record: bool,
) -> (Snapshot, Vec<Value>) {
    assert_eq!(initial.len(), pairs.len());
    let sweep = mode != Mode::Fixed;
    let asymmetric = matches!(mode, Mode::Asymmetric | Mode::Load(_));
    let performance = mode == Mode::Performance || asymmetric;
    let mut shared = None;
    let mut responses = std::collections::VecDeque::new();
    let branches = (pairs.len() - 1) / 2;
    let mut used_all = false;
    let mut records = Vec::new();
    let bank = graph_snapshot(pairs, initial, "evm:31337");
    for &(cap, total) in cases {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        cfg.token = "explicit-full-graph-test-credential".into();
        if performance {
            assert_eq!(cfg.config.api.quote_timeout_ms, 1500);
            assert_eq!(cfg.config.routing.quote_ttl_ms, 5000);
        } else if total == 32 || sweep {
            cfg.config.api.quote_timeout_ms = 60000;
            cfg.config.routing.quote_ttl_ms = 60000;
        } else {
            cfg.config.api.quote_timeout_ms = 10000;
        }
        cfg.config.routing.max_hops = 3;
        cfg.config.routing.max_candidates = cap;
        cfg.config.routing.max_splits = branches;
        cfg.config.routing.split_parts = 4;
        cfg.config.routing.max_allocation_evaluations = Some(if total == 32 { 4096 } else { 1500 });
        // The previous search stopped at 102/103 evaluations. Leave room
        // for only a few extra probes and require explicit truncation.
        const TIGHT: usize = 105;
        let limited = (!sweep && branches == 3 && total == 53).then(|| {
            let mut tight = cfg.clone();
            tight.config.routing.max_allocation_evaluations = Some(TIGHT);
            let api = Api::new(tight).unwrap();
            api.replica.install_baseline(bank.clone()).unwrap();
            api
        });
        let make_api = || {
            let api = Api::new(cfg).unwrap();
            api.replica.install_baseline(bank.clone()).unwrap();
            api
        };
        let api = if let Mode::Load(width) = mode {
            if shared.is_none() {
                let api = make_api();
                responses = concurrent_graph::measure(&api, cases, width).await;
                shared = Some(api);
            }
            shared.as_ref().unwrap().clone()
        } else {
            make_api()
        };
        for (from, to) in [(31, 35), (35, 31)] {
            let mut paths = Vec::new();
            enumerate(
                pairs,
                from,
                to,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut paths,
            );
            assert_eq!(paths.len(), branches);
            for out in [false, true] {
                let (uri, req) = quote_request(from, to, total, out);
                let mut timing = None;
                let (q, elapsed_ns, status) = if matches!(mode, Mode::Load(_)) {
                    let response = responses.pop_front().unwrap();
                    assert_eq!(response.request, req);
                    timing = Some(response.timing);
                    (response.quote, response.elapsed_ns, response.status)
                } else if performance {
                    measure_http(&api, uri, &req).await
                } else {
                    let (q, us) = timed_quote(&api, uri, &req).await;
                    (q, u64::try_from(us * 1000).unwrap(), 200)
                };
                let elapsed_us = elapsed_ns / 1000;
                let oracle = exhaustive(initial, &paths, out, total);
                let (best, plans) = (oracle.best, oracle.count);
                if performance {
                    records.push(json!({"from":from,"to":to,"total":total,"request":req,"quote":q,
                                        "status":status,"elapsed_ns":elapsed_ns,"best":best.to_string(),"plans":plans}));
                    if asymmetric {
                        let row = records.last_mut().unwrap();
                        if let Some(timing) = timing {
                            row["timing"] = timing;
                        }
                        row["paths"] = json!(paths);
                        row["best_plan"] = json!(oracle.plan);
                        row["single"] = json!(oracle.single.map(|(value, index)| {
                            json!({"path_index":index,"value":value.to_string()})
                        }));
                    }
                    if status != 200 {
                        continue;
                    }
                }
                let actual = replay(&q, initial, &paths, out, total);
                let used = q["routes"].as_array().unwrap().len();
                assert!((1..=cap).contains(&used));
                used_all |= used == branches;
                if branches == 2 {
                    assert_eq!(used, cap);
                }
                if performance {
                    records.last_mut().unwrap()["actual"] = json!(actual.to_string());
                } else if record {
                    records.push(json!({"snapshot":bank,"request":req,"quote":q,
                                        "best":best.to_string(),"actual":actual.to_string()}));
                }
                let gap = if out {
                    actual.checked_sub(best)
                } else {
                    best.checked_sub(actual)
                }
                .unwrap();
                println!(
                    "{} {from}->{to} total={total} cap={cap} used={used} best={best} actual={actual} gap={gap} elapsed_us={elapsed_us}",
                    req["kind"]
                );
                let quality = &q["quality"];
                if asymmetric {
                    let row = records.last_mut().unwrap();
                    row["gap_atoms"] = json!(gap);
                    row["evaluations"] = quality["allocationSearch"]["evaluations"].clone();
                    row["gain_vs_single_atoms"] = json!(oracle.single.map(|(single, _)| {
                        if out {
                            i128::from(single) - i128::from(actual)
                        } else {
                            i128::from(actual) - i128::from(single)
                        }
                    }));
                }
                let digest = quality["retainedAllocationV2PoolStateSha256"]
                    .as_str()
                    .expect("missing retained V2 state digest");
                assert_eq!(digest.len(), 64);
                assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
                let search = &quality["candidateSearch"];
                if !performance {
                    assert_eq!(search["retainedPaths"], cap);
                    assert_eq!(search["candidateLimitDropped"], branches - cap);
                }
                println!(
                    "reasons={} evaluations={}",
                    quality["budgetReasons"], quality["allocationSearch"]["evaluations"]
                );
                if branches == 2 {
                    assert_eq!(quality["budgetExhausted"], cap == 1);
                    assert_eq!(
                        quality["budgetReasons"],
                        if cap == 1 {
                            json!(["CANDIDATE_LIMIT"])
                        } else {
                            json!([])
                        }
                    );
                } else {
                    let flow = if from == 31 {
                        "sharedPrefix"
                    } else {
                        "sharedSuffix"
                    };
                    if performance {
                        records.last_mut().unwrap()["budget_ok"] =
                            json!(performance_budget_ok(quality, flow));
                    } else {
                        let cut = quality["sharedSearch"][flow]["branchTruncated"]
                            .as_bool()
                            .unwrap();
                        assert_eq!(quality["budgetExhausted"], cut);
                        assert_eq!(
                            quality["budgetReasons"],
                            if cut {
                                json!(["SHARED_BRANCH_LIMIT"])
                            } else {
                                json!([])
                            }
                        );
                        if !sweep {
                            assert_eq!(cut, total == 53 || (out && from == 31));
                        }
                    }
                    if sweep {
                        assert_eq!(
                            q["searchPolicyLimits"]["policyVersion"],
                            "quote-search-policy/223"
                        );
                        // The shared suffix needs more than 128 intermediate atoms.
                        // Compare against independent positive splits on its fixed branches.
                        if !asymmetric && from == 35 && out {
                            let expected = match total {
                                100 => Some("191"),
                                105 => Some("211"),
                                106 => Some("216"),
                                107 => Some("219"),
                                117 => Some("264"),
                                118 => Some("269"),
                                125 => Some("305"),
                                126 => Some("311"),
                                _ => None,
                            };
                            if let Some(sell) = expected {
                                assert_eq!(quality[flow]["candidate"]["sellAmount"], sell);
                            }
                        }
                        if !performance && total <= 80 {
                            assert_eq!(gap, 0, "from={from} total={total} exact_out={out}");
                        }
                        if !performance {
                            let candidate = &quality[flow]["candidate"];
                            match (from, total, out) {
                                // Policies /213 and /214 missed ordinary three-way fills.
                                (31, 42, false) => assert_eq!((best, actual), (32, 32)),
                                (31, 42, true) => assert_eq!((best, actual), (55, 55)),
                                (31, 47, false) => assert_eq!((best, actual), (36, 36)),
                                // Prior shared candidates missed these fixed splits by one atom.
                                (31, 63, false) => assert_eq!(candidate["buyAmount"], "47"),
                                (35, 82, false) => assert_eq!(candidate["buyAmount"], "58"),
                                (35, 58, true) => assert_eq!(candidate["sellAmount"], "82"),
                                _ => {}
                            }
                            let allocation = &quality["allocationSearch"];
                            assert_eq!(allocation["maxEvaluations"], 1500);
                            assert!(allocation["evaluations"].as_u64().unwrap() <= 1500);
                        }
                        let claim = quality["optimalityClaim"].as_str().unwrap();
                        let scoped = if out {
                            matches!(
                                claim,
                                "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ALLOCATIONS"
                                    | "MINIMUM_RAW_INPUT_WITHIN_EVALUATED_ORDERED_GRID"
                            )
                        } else {
                            matches!(
                                claim,
                                "HEURISTIC_WITHIN_SCOPE"
                                    | "MAXIMUM_RAW_OUTPUT_WITHIN_EVALUATED_ALLOCATIONS"
                                    | "MAXIMUM_RAW_OUTPUT_WITHIN_EVALUATED_ORDERED_GRID"
                            )
                        };
                        assert!(scoped, "gap={gap} claim={claim}");
                        println!("plans={plans} claim={claim}");
                    }
                    if total == 32 {
                        assert_eq!(quality["allocationSearch"]["evaluations"], 2979);
                    } else if !sweep && !out {
                        assert_eq!((best, actual, used), (40, 40, 3));
                        let (limited_q, elapsed_us) =
                            timed_quote(limited.as_ref().unwrap(), uri, &req).await;
                        let received = replay(&limited_q, initial, &paths, out, total);
                        assert!((1..=best).contains(&received));
                        let limited_quality = &limited_q["quality"];
                        let allocation = &limited_quality["allocationSearch"];
                        assert_eq!(allocation["maxEvaluations"], TIGHT);
                        assert_eq!(allocation["evaluations"], TIGHT);
                        assert_eq!(allocation["exhaustiveWithinGrid"], true);
                        assert_eq!(allocation["allocationLimitHit"], true);
                        assert_eq!(allocation["budgetExhausted"], true);
                        assert_eq!(limited_quality["budgetExhausted"], true);
                        let three_routes = limited_q["routes"].as_array().unwrap().len() == 3;
                        assert_eq!(
                            limited_quality["sharedSearch"][flow]["branchTruncated"],
                            three_routes
                        );
                        assert_eq!(
                            limited_quality["budgetReasons"],
                            if three_routes {
                                json!(["ALLOCATION_LIMIT", "SHARED_BRANCH_LIMIT"])
                            } else {
                                json!(["ALLOCATION_LIMIT"])
                            }
                        );
                        println!(
                            "EXACT_IN {from}->{to} total={total} budget={TIGHT} actual={received} elapsed_us={elapsed_us}"
                        );
                    }
                }
                if !performance {
                    assert_eq!(quality["allocationSearch"]["exhaustiveWithinGrid"], true);
                    assert_eq!(quality["allocationSearch"]["budgetExhausted"], false);
                }
                assert_eq!(
                    quality["objectiveBound"]["candidatePaths"], cap,
                    "{quality}"
                );
                let bound = if cap == 1 {
                    assert!(gap > 0);
                    let bound = &quality["graphObjectiveBound"];
                    assert_eq!(
                        bound["scope"], "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_GRAPH",
                        "{quality}"
                    );
                    assert_eq!(bound["candidatePaths"], paths.len());
                    bound
                } else {
                    if branches == 2 || total == 32 {
                        assert_eq!(gap, 0);
                    }
                    &quality["objectiveBound"]
                };
                let limit = atoms(&bound["limitAtoms"]);
                let distance = if out {
                    actual.checked_sub(limit)
                } else {
                    limit.checked_sub(actual)
                }
                .unwrap();
                assert!(distance >= gap);
                assert_eq!(atoms(&bound["gapAtoms"]), distance);
            }
        }
    }
    assert!(responses.is_empty());
    if !sweep {
        assert!(used_all, "no quote exercised every shared branch");
    }
    (bank, records)
}
