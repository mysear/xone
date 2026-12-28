use super::*;
use std::cell::Cell;

const WIDTH: usize = 256;

#[test]
fn capacity_seed_errors_reach_allocation_finish_at_each_checkpoint() {
    let mut pools = Vec::new();
    let shared = [edge_builder(false, &mut pools)("A", "B")];
    let by_id = BTreeMap::new();
    let half = Amount(1u32.into());
    let target = Amount(2u32.into());
    let execution = AllocationExecution {
        runtime: OptimizationExecution {
            budget: None,
            funds: None,
        },
        refinement_until: Some(Instant::now()),
    };
    // The disjoint pass fails, the shared pass fills, and skipping the
    // first path still leaves a conflict. Check after each pass and inside
    // the bounded fallback, before any shared order can be emitted.
    for stop in [2, 3, 4, 5] {
        for code in [REFINEMENT_CUTOFF, "BUDGET_EXHAUSTED", "TEST_PROBE_ERROR"] {
            let checks = Cell::new(0);
            let mut seeds = capacity_seed_results(
                &by_id,
                &target,
                2,
                None,
                false,
                &[],
                (0..3).map(|i| (i, &half, &half, shared.as_slice())),
                || {
                    checks.set(checks.get() + 1);
                    if checks.get() == stop {
                        Err(err(code))
                    } else {
                        Ok(())
                    }
                },
            );
            let error = seeds.next().unwrap().unwrap_err();
            assert_eq!(error.0, code);
            let finished = execution.finish_allocation(Err(error), true);
            if code == REFINEMENT_CUTOFF {
                assert_eq!(finished.unwrap(), (true, false));
            } else {
                assert_eq!(finished.unwrap_err().0, code);
            }
        }
    }
}

#[test]
fn capacity_seed_check_limit_is_visible_even_when_the_grid_finishes() {
    let mut pools = Vec::new();
    let mut add = edge_builder(false, &mut pools);
    let shared = add("B", "C");
    let mut paths = (0..32)
        .map(|_| PathQuote {
            edges: vec![add("A", "B"), shared.clone()],
            tokens: vec!["A".into(), "B".into(), "C".into()],
            amount_in: Amount(3u32.into()),
            amount_out: Amount(1u32.into()),
        })
        .collect::<Vec<_>>();
    drop(add);
    let target = Amount(6u32.into());
    let limits = OptimizationLimits {
        parts: 6,
        max_splits: 2,
        max_evaluations: 20_000,
    };
    let optimize = |paths: &[PathQuote], cutoff| {
        optimize_with_refinement_cutoff(
            &pools,
            paths,
            &target,
            &Amount::zero(),
            limits,
            OptimizationExecution {
                budget: None,
                funds: None,
            },
            cutoff,
        )
        .unwrap()
    };
    // Every pair shares B-C. The disjoint fallback needs n * (n + 1)
    // checks: 992 fits, 1056 crosses the 1024-check cap. Neither hits the
    // route cap, nor can an off-grid proposal remain with one part per atom.
    for n in [31, 32] {
        let result = optimize(
            &paths[..n],
            Instant::now() + std::time::Duration::from_secs(30),
        );
        assert!(result.grid_exhaustive);
        assert!(result.evaluations < limits.max_evaluations);
        assert!(!result.refinement_deadline_hit);
        assert_eq!(result.allocation_limit_hit, n == 32);
        assert_eq!(result.budget_exhausted, n == 32);
    }

    // A single full probe establishes the incumbent before capacity search.
    // The expired soft cutoff must leave that allocation available.
    paths[0].amount_in = target.clone();
    paths[0].amount_out = Amount(4u32.into());
    let result = optimize(&paths, Instant::now());
    assert!(result.refinement_deadline_hit && result.budget_exhausted);
    assert!(!result.grid_exhaustive);
    assert_eq!(result.evaluations, 1);
    assert_eq!(result.allocation.sell_amount, target);
    assert_eq!(result.allocation.gross_buy_amount, paths[0].amount_out);
    assert_eq!(result.allocation.routes[0].path.edges, paths[0].edges);
}

fn edge_builder(out: bool, pools: &mut Vec<Pool>) -> impl FnMut(&str, &str) -> Edge + '_ {
    let snapshot: xone_domain::Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    move |from: &str, to: &str| {
        let mut pool = snapshot.pools[0].clone();
        pool.pool_id = format!("0x{:040x}", pools.len() + 1);
        pool.token0 = from.into();
        pool.token1 = to.into();
        let edge = Edge {
            pool_id: pool.pool_id.clone(),
            protocol: pool.protocol.clone(),
            from_token: None,
            to: (if out { from } else { to }).into(),
            zero_for_one: !out,
            orca_two_hop: false,
        };
        pools.push(pool);
        edge
    }
}

fn dense_graph(out: bool, late: bool) -> (Vec<Pool>, Vec<[Edge; 4]>) {
    let mut pools = Vec::new();
    let mut add = edge_builder(out, &mut pools);
    let first = [add("A", "B"), add("A", "B")];
    let middle = (0..WIDTH).map(|_| add("B", "C")).collect::<Vec<_>>();
    let penultimate = [add("C", "D"), add("C", "D")];
    let last = add("D", "E");
    drop(add);
    let paths = (0..WIDTH)
        .map(|i| {
            // All early paths still share A-B after stripping D-E or C-D-E.
            // The late alternative avoids A-B, but collides with path 1 at B-C.
            let alternate = late && i == WIDTH - 1;
            let mut path = [
                first[usize::from(alternate)].clone(),
                middle[if alternate { 1 } else { i }].clone(),
                penultimate[if alternate { 0 } else { i % 2 }].clone(),
                last.clone(),
            ];
            if out {
                path.reverse();
            }
            path
        })
        .collect();
    (pools, paths)
}

#[test]
fn direct_and_mapped_segments_share_one_ordered_pair_budget() {
    for out in [false, true] {
        let mut pools = Vec::new();
        let mut add = edge_builder(out, &mut pools);
        let specified = add("A", "B");
        let counter = add("B", "C");
        // Both groups have three compatible pairs. Present the mapped
        // group first to make the direct pass's priority observable.
        let paths = (0..6)
            .map(|i| {
                let mut path = if i < 3 {
                    [specified.clone(), add("B", "C")]
                } else {
                    [add("A", "B"), counter.clone()]
                };
                if out {
                    path.reverse();
                }
                path
            })
            .collect::<Vec<_>>();
        drop(add);
        let routes = paths
            .iter()
            .enumerate()
            .map(|(index, edges)| ReserveSplitRoute {
                index,
                edges,
                pools: edges.iter().map(|e| e.pool_id.as_str()).collect(),
                reserve_only: true,
                has_reserve: true,
            })
            .collect::<Vec<_>>();
        let index = constant_product_bound::PoolIndex::new(&pools).unwrap();
        let quantity = if out {
            Quantity::Output
        } else {
            Quantity::Input
        };
        let batches = shared_curve_batches(
            &index,
            &routes,
            &Amount(2000u32.into()),
            3,
            quantity,
            || true,
        );
        let expected = [(3, 4), (3, 5), (4, 5), (0, 1)];
        assert_eq!(batches.len(), expected.len());
        for (batch, (left, right)) in batches.into_iter().zip(expected) {
            let orders = batch
                .map(|plan| {
                    assert_eq!(&plan[0].1 + &plan[1].1, BigUint::from(2000u32));
                    (plan[0].0, plan[1].0)
                })
                .collect::<Vec<_>>();
            assert_eq!(
                orders,
                [(left, right), (right, left), (left, right), (right, left)]
            );
        }
    }
}

#[test]
fn shared_curve_candidates_preserve_order_across_mask_words() {
    let expected = [63, 64, 127, 128, 191, 192, 254];
    for out in [false, true] {
        let (_, mut paths) = dense_graph(out, true);
        let target = paths.pop().unwrap();
        let quantity = if out {
            Quantity::Output
        } else {
            Quantity::Input
        };
        let ab = if out { 3 } else { 0 };
        // Only the boundary routes avoid reusing the target's A-B pool
        // after divergence. The final word also has one unoccupied bit.
        for (i, path) in paths.iter_mut().enumerate() {
            if !expected.contains(&i) {
                path[ab] = target[ab].clone();
            }
        }
        let routes = paths
            .iter()
            .enumerate()
            .map(|(index, edges)| ReserveSplitRoute {
                index,
                edges,
                pools: edges.iter().map(|e| e.pool_id.as_str()).collect(),
                reserve_only: true,
                has_reserve: true,
            })
            .collect::<Vec<_>>();
        let mut group = SharedCurveGroup::default();
        for route in &routes {
            group.push(route, quantity);
        }
        let found = group
            .candidates(&target, quantity)
            .map(|route| route.index)
            .collect::<Vec<_>>();
        assert_eq!(found, expected);
    }
}

#[test]
fn dense_shared_branches_preserve_order_and_work_bound() {
    let mut max_checks = 0;
    for out in [false, true] {
        for late in [false, true] {
            let (pools, paths) = dense_graph(out, late);
            let index = constant_product_bound::PoolIndex::new(&pools).unwrap();
            let routes = paths
                .iter()
                .enumerate()
                .map(|(index, edges)| ReserveSplitRoute {
                    index,
                    edges,
                    pools: edges.iter().map(|e| e.pool_id.as_str()).collect(),
                    reserve_only: true,
                    has_reserve: true,
                })
                .collect::<Vec<_>>();
            let checks = Cell::new(0);
            let quantity = if out {
                Quantity::Output
            } else {
                Quantity::Input
            };
            let start = Instant::now();
            let batches = shared_curve_batches(
                &index,
                &routes,
                &Amount(2000u32.into()),
                3,
                quantity,
                || {
                    checks.set(checks.get() + 1);
                    true
                },
            );
            eprintln!(
                "dense exact_out={out} late={late} elapsed={:?} checks={} pairs={}",
                start.elapsed(),
                checks.get(),
                batches.len()
            );
            max_checks = max_checks.max(checks.get());
            if !late {
                assert!(batches.is_empty());
                continue;
            }
            // Independent reference: equal reserves at each hop and equal
            // branch lengths give a 1000:1000 split for either objective.
            assert_eq!(batches.len(), 4);
            for (batch, left) in batches.into_iter().zip([0, 2, 3, 4]) {
                let mut expected = Vec::new();
                for amount in [1000u32, 1001] {
                    let a = (left, BigUint::from(amount));
                    let b = (WIDTH - 1, BigUint::from(2000 - amount));
                    expected.push(vec![a.clone(), b.clone()]);
                    expected.push(vec![b, a]);
                }
                assert_eq!(batch.collect::<Vec<_>>(), expected);
            }
        }
    }
    // Deadline checks expose pairwise scans without relying on host timing.
    assert!(max_checks < 8 * WIDTH, "observed {max_checks} checks");
}
