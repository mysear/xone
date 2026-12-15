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
        let invariant = *x * 1000 * *y;
        let adjusted = |sold: u64, bought: u64| (*x * 1000 + sold * 997) * (*y - bought);
        let (sold, bought) = if out {
            if specified >= *y {
                return None;
            }
            (
                (1..=1000).find(|&n| adjusted(n, specified) > invariant)?,
                specified,
            )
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

fn exhaustive(initial: &[(u64, u64)], paths: &[Path], out: bool, total: u64) -> (u64, u64) {
    let mut values = Vec::new();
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
        values.push(value);
    });
    // Ordered choices of k paths times C(total - 1, k - 1), before feasibility.
    if paths.len() == 2 {
        assert_eq!(counts, [2, 104]);
    } else {
        assert_eq!(counts, [3, 6 * (total - 1), 3 * (total - 1) * (total - 2)]);
    }
    let best = if out {
        values.into_iter().filter(|&n| n <= 1000).min().unwrap()
    } else {
        values.into_iter().max().unwrap()
    };
    (best, counts.iter().sum())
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
        false,
    )
    .await;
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
        false,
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
    check_graph(&three_branches(), &cases, "XONE_THREE_SWEEP_OUTPUT", true).await;
}

async fn timed_quote(api: &Api, uri: &str, req: &Value) -> (Value, u128) {
    let body = Body::from(req.to_string());
    let start = std::time::Instant::now();
    let quote = call(api, Request::post(uri), body).await;
    (quote, start.elapsed().as_micros())
}

async fn check_graph(pairs: &[Pair], cases: &[(usize, u64)], variable: &str, sweep: bool) {
    let output = std::env::var_os(variable);
    let initial: Vec<_> = pairs.iter().map(|&(_, _, r)| (r, r)).collect();
    let branches = (pairs.len() - 1) / 2;
    let mut used_all = false;
    let mut records = Vec::new();
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    let template = bank.pools[0].clone();
    bank.pools = pairs
        .iter()
        .copied()
        .enumerate()
        .map(|(i, (a, b, reserve))| {
            let mut pool = template.clone();
            pool.pool_id = address(i as u8 + 1);
            pool.token0 = address(a);
            pool.token1 = address(b);
            pool.reserve0 = Amount(reserve.into());
            pool.reserve1 = Amount(reserve.into());
            pool
        })
        .collect();
    bound_v2_snapshot::bind(&mut bank);
    for &(cap, total) in cases {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        cfg.token = "explicit-full-graph-test-credential".into();
        cfg.config.api.quote_timeout_ms = if total == 32 || sweep { 60000 } else { 10000 };
        if total == 32 || sweep {
            cfg.config.routing.quote_ttl_ms = 60000;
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
        let api = Api::new(cfg).unwrap();
        api.replica.install_baseline(bank.clone()).unwrap();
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
                let (q, elapsed_us) = timed_quote(&api, uri, &req).await;
                let (best, plans) = exhaustive(&initial, &paths, out, total);
                let actual = replay(&q, &initial, &paths, out, total);
                let used = q["routes"].as_array().unwrap().len();
                assert!((1..=cap).contains(&used));
                used_all |= used == branches;
                if branches == 2 {
                    assert_eq!(used, cap);
                }
                if output.is_some() {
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
                let digest = quality["retainedAllocationV2PoolStateSha256"]
                    .as_str()
                    .expect("missing retained V2 state digest");
                assert_eq!(digest.len(), 64);
                assert!(digest.bytes().all(|b| b.is_ascii_hexdigit()));
                let search = &quality["candidateSearch"];
                assert_eq!(search["retainedPaths"], cap);
                assert_eq!(search["candidateLimitDropped"], branches - cap);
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
                    if sweep {
                        assert_eq!(
                            q["searchPolicyLimits"]["policyVersion"],
                            "quote-search-policy/215"
                        );
                        if total <= 80 {
                            assert_eq!(gap, 0, "from={from} total={total} exact_out={out}");
                        }
                        // Policy /214 returned 31 at 42 despite a 32-atom three-way fill.
                        // Policy /213 needed 58 input at 42 and returned 35 at 47.
                        match (from, total, out) {
                            (31, 42, false) => assert_eq!((best, actual), (32, 32)),
                            (31, 42, true) => assert_eq!((best, actual), (55, 55)),
                            (31, 47, false) => assert_eq!((best, actual), (36, 36)),
                            _ => {}
                        }
                        let allocation = &quality["allocationSearch"];
                        assert_eq!(allocation["maxEvaluations"], 1500);
                        assert!(allocation["evaluations"].as_u64().unwrap() <= 1500);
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
                    } else {
                        assert_eq!(cut, total == 53 || (out && from == 31));
                    }
                    if total == 32 {
                        assert_eq!(quality["allocationSearch"]["evaluations"], 2979);
                    } else if !sweep && !out {
                        assert_eq!((best, actual, used), (40, 40, 3));
                        let (limited_q, elapsed_us) =
                            timed_quote(limited.as_ref().unwrap(), uri, &req).await;
                        let received = replay(&limited_q, &initial, &paths, out, total);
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
                assert_eq!(quality["allocationSearch"]["exhaustiveWithinGrid"], true);
                assert_eq!(quality["allocationSearch"]["budgetExhausted"], false);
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
    if !sweep {
        assert!(used_all, "no quote exercised every shared branch");
    }
    if let Some(path) = output {
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &records).unwrap();
    }
}
