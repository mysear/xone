use super::{bound_v2_snapshot, call, json, Amount, Api, Body, Request, Snapshot, Value};

const TOTAL: u64 = 53;
// A-B branches through C or D and joins at E. Reversing the pair changes
// the shared prefix into a shared suffix. All initial reserves are symmetric.
const PAIRS: [(u8, u8, u64); 5] = [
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

fn enumerate(token: u8, target: u8, seen: &mut Vec<u8>, path: &mut Path, paths: &mut Vec<Path>) {
    if token == target {
        paths.push(path.clone());
        return;
    }
    if path.len() == 3 {
        return;
    }
    seen.push(token);
    for (i, (a, b, _)) in PAIRS.into_iter().enumerate() {
        if a != token && b != token {
            continue;
        }
        let next = if token == a { b } else { a };
        if !seen.contains(&next) {
            path.push((i, token == a));
            enumerate(next, target, seen, path, paths);
            path.pop();
        }
    }
    seen.pop();
}

type Reserves = [(u64, u64); PAIRS.len()];
fn initial() -> Reserves {
    PAIRS.map(|(_, _, r)| (r, r))
}

// Solve the pair invariant directly in atoms. Simple paths touch each pool
// once, so ExactOut can update in reverse within a path, never across paths.
fn fill(state: &mut Reserves, path: &Path, amount: u64, out: bool) -> Option<Vec<u64>> {
    let mut trace = vec![amount];
    for i in 0..path.len() {
        let (pool, zero) = path[if out { path.len() - 1 - i } else { i }];
        let (a, b) = &mut state[pool];
        let (x, y) = if zero { (a, b) } else { (b, a) };
        let specified = *trace.last().unwrap();
        let accepts =
            |sold: u64, bought: u64| (*x * 1000 + sold * 997) * (*y - bought) >= *x * 1000 * *y;
        let (sold, bought) = if out {
            if specified >= *y {
                return None;
            }
            ((1..=1000).find(|&n| accepts(n, specified))?, specified)
        } else {
            (specified, (1..*y).rev().find(|&n| accepts(specified, n))?)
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

fn exhaustive(paths: &[Path], out: bool) -> u64 {
    let value = |trace: &[u64]| {
        if out {
            trace[0]
        } else {
            trace[trace.len() - 1]
        }
    };
    let mut values = Vec::new();
    for first in paths {
        for amount in 1..=TOTAL {
            let mut state = initial();
            let Some(trace) = fill(&mut state, first, amount, out) else {
                continue;
            };
            if amount == TOTAL {
                values.push(value(&trace));
            } else {
                for second in paths.iter().filter(|p| *p != first) {
                    let mut after_first = state;
                    if let Some(rest) = fill(&mut after_first, second, TOTAL - amount, out) {
                        values.push(value(&trace) + value(&rest));
                    }
                }
            }
        }
    }
    if out {
        values.into_iter().filter(|&n| n <= 1000).min().unwrap()
    } else {
        values.into_iter().max().unwrap()
    }
}

fn atoms(value: &Value) -> u64 {
    value.as_str().unwrap().parse().unwrap()
}

fn replay(q: &Value, paths: &[Path], out: bool, cap: usize) -> u64 {
    let mut state = initial();
    let (mut sold, mut bought) = (0, 0);
    let routes = q["routes"].as_array().unwrap();
    assert_eq!(routes.len(), cap);
    assert_eq!(q["routeSettlements"].as_array().unwrap().len(), cap);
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
    assert_eq!(if out { bought } else { sold }, TOTAL);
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
    let output = std::env::var_os("XONE_SMALL_GRAPH_OUTPUT");
    let mut records = Vec::new();
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    let template = bank.pools[0].clone();
    bank.pools = PAIRS
        .into_iter()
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
    for cap in [1, 2] {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        cfg.token = "explicit-full-graph-test-credential".into();
        cfg.config.api.quote_timeout_ms = 10000;
        cfg.config.routing.max_hops = 3;
        cfg.config.routing.max_candidates = cap;
        cfg.config.routing.max_splits = 2;
        cfg.config.routing.split_parts = 4;
        cfg.config.routing.max_allocation_evaluations = Some(1500);
        let api = Api::new(cfg).unwrap();
        api.replica.install_baseline(bank.clone()).unwrap();
        for (from, to) in [(31, 35), (35, 31)] {
            let mut paths = Vec::new();
            enumerate(from, to, &mut Vec::new(), &mut Vec::new(), &mut paths);
            assert_eq!(paths.len(), 2);
            for out in [false, true] {
                let mut req = json!({
                    "chainKey":"evm:31337", "sellToken":address(from), "buyToken":address(to),
                    "caller":address(51), "recipient":address(52), "verification":"FAST",
                    "slippageBps":0, "constraints":{"maxHops":3}
                });
                let uri = if out {
                    req["kind"] = json!("EXACT_OUT");
                    req["buyAmount"] = json!(TOTAL.to_string());
                    req["maxSellAmount"] = json!("1000");
                    "/v1/quote-exact-out"
                } else {
                    req["kind"] = json!("EXACT_IN");
                    req["sellAmount"] = json!(TOTAL.to_string());
                    "/v1/quote"
                };
                let q = call(&api, Request::post(uri), Body::from(req.to_string())).await;
                let best = exhaustive(&paths, out);
                let actual = replay(&q, &paths, out, cap);
                if output.is_some() {
                    records.push(json!({"snapshot":bank,"request":req,"quote":q,
                                        "best":best.to_string(),"actual":actual.to_string()}));
                }
                let gap = if out { actual - best } else { best - actual };
                println!(
                    "{} {from}->{to} cap={cap} best={best} actual={actual} gap={gap}",
                    req["kind"]
                );
                let quality = &q["quality"];
                let search = &quality["candidateSearch"];
                assert_eq!(search["retainedPaths"], cap);
                assert_eq!(search["candidateLimitDropped"], 2 - cap);
                assert_eq!(quality["budgetExhausted"], cap == 1);
                assert_eq!(quality["allocationSearch"]["exhaustiveWithinGrid"], true);
                assert_eq!(quality["allocationSearch"]["budgetExhausted"], false);
                if cap == 1 {
                    assert!(gap > 0);
                    assert!(quality["budgetReasons"]
                        .as_array()
                        .unwrap()
                        .contains(&json!("CANDIDATE_LIMIT")));
                    assert_eq!(quality["objectiveBound"]["candidatePaths"], 1);
                    let bound = &quality["graphObjectiveBound"];
                    assert_eq!(
                        bound["scope"], "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_GRAPH",
                        "{quality}"
                    );
                    assert_eq!(bound["candidatePaths"], paths.len());
                    let limit = atoms(&bound["limitAtoms"]);
                    let distance = if out { actual - limit } else { limit - actual };
                    assert!(distance >= gap);
                    assert_eq!(atoms(&bound["gapAtoms"]), distance);
                } else {
                    assert_eq!(gap, 0);
                }
            }
        }
    }
    if let Some(path) = output {
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &records).unwrap();
    }
}
