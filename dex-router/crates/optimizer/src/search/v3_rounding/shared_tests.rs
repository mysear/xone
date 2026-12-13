use super::{active_shared_starts, tests::pool};
use crate::{
    constant_product_bound::PoolIndex,
    reserve_curve_bound::Quantity,
    search::{off_grid_proposals, OptimizationLimits},
    OptimizationExecution,
};
use num_bigint::BigUint;
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use xone_domain::{Amount, Pool};
use xone_routing::{evaluate_path_with_funds, exact_out::evaluate_path, Edge, Funds, PathQuote};

fn fork() -> [Pool; 3] {
    // The two fee tiers share one physical pool on the other side of the bridge.
    // All full fills stay inside +/-600, despite the deeper outer ticks.
    let mut pools = [pool(3000), pool(500), pool(500)];
    pools[2].pool_id = "0x0000000000000000000000000000000000001234".into();
    pools[2].token0 = pools[0].token1.clone();
    pools[2].token1 = "0x0303030303030303030303030303030303030303".into();
    for (p, (active, extra)) in pools.iter_mut().zip([
        (1_000_000_000_000u64, 99_000_000_000_000i64),
        (3_700_000_000_000, 0),
        (1_800_000_000_000, 55_000_000_000_000),
    ]) {
        let v = p.v3.as_mut().unwrap();
        v.liquidity = Amount(active.into());
        if extra != 0 {
            for t in &mut v.ticks {
                t.liquidity_gross = Amount(extra.unsigned_abs().into());
                t.liquidity_net = (i64::from(t.tick.signum()) * extra).to_string();
            }
        }
        v.validate().unwrap();
    }
    pools
}

#[test]
fn shared_v3_prefix_and_suffix_compete_in_both_execution_orders() {
    let pools = fork();
    let index = PoolIndex::new(&pools).unwrap();
    let state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect::<BTreeMap<_, _>>();
    let total = Amount(20_000_000_000u64.into());
    let cap = Amount(21_000_000_000u64.into());
    let limits = OptimizationLimits {
        parts: 20,
        max_splits: 2,
        max_evaluations: 16,
    };
    let funds = Funds {
        sender: "0x000000000000000000000000000000000000dead",
        recipient: "0x000000000000000000000000000000000000beef",
    };
    let execution = OptimizationExecution {
        budget: None,
        funds: Some(funds),
    };
    for suffix in [true, false] {
        let [a, b, common] = pools.each_ref().map(|p| Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: p.protocol.clone(),
            pool_id: p.pool_id.clone(),
            zero_for_one: suffix,
            to: if suffix { &p.token1 } else { &p.token0 }.clone(),
        });
        let paths = [&a, &b].map(|edge| {
            if suffix {
                [edge.clone(), common.clone()]
            } else {
                [common.clone(), edge.clone()]
            }
        });
        let outputs = paths
            .each_ref()
            .map(|p| evaluate_path(&mut state.clone(), p, &total, funds).unwrap());
        let inputs = outputs.each_ref().map(|q| PathQuote {
            tokens: q.tokens.clone(),
            edges: q.edges.clone(),
            amount_in: total.clone(),
            amount_out: evaluate_path_with_funds(&mut state.clone(), &q.edges, &total, funds)
                .unwrap(),
        });
        let until = Instant::now() + Duration::from_secs(30);
        let sell = crate::optimize_with_refinement_cutoff(
            &pools,
            inputs.as_slice(),
            &total,
            &Amount::zero(),
            limits,
            execution,
            until,
        )
        .unwrap();
        let buy = crate::exact_out::optimize_with_refinement_cutoff(
            &pools, &outputs, &total, &cap, limits, execution, until,
        )
        .unwrap();
        assert_eq!(
            &buy.allocation.required_input.0 + &buy.allocation.unused_input_budget.0,
            cap.0
        );
        let route = |edges: &[Edge]| paths.iter().position(|p| p.as_slice() == edges).unwrap();
        let sold = sell
            .allocation
            .routes
            .iter()
            .map(|r| (route(&r.path.edges), r.amount_in.0.clone()))
            .collect::<Vec<_>>();
        let bought = buy
            .allocation
            .routes
            .iter()
            .map(|r| (route(&r.edges), r.amount_out.0.clone()))
            .collect::<Vec<_>>();
        for (qty, mode, selected, amount, evaluations) in [
            (
                Quantity::Input,
                "ExactIn",
                sold,
                sell.allocation.gross_buy_amount.0,
                sell.evaluations,
            ),
            (
                Quantity::Output,
                "ExactOut",
                bought,
                buy.allocation.required_input.0,
                buy.evaluations,
            ),
        ] {
            assert!(evaluations <= limits.max_evaluations);
            let mapped = suffix == matches!(qty, Quantity::Output);
            let segment = mapped.then_some(std::slice::from_ref(&common));
            let branches = [&a, &b].map(std::slice::from_ref);
            let active =
                active_shared_starts(&index, branches, segment, &total, qty, || true).unwrap();
            let reserve = index
                .shared_branch_starts(branches, segment, &total, qty, || true)
                .unwrap();
            if mapped {
                let unmapped =
                    active_shared_starts(&index, branches, None, &total, qty, || true).unwrap();
                assert_ne!(active[0], unmapped[0]);
            }
            let plans = off_grid_proposals(
                &pools,
                paths.iter().map(|p| p.as_slice()).enumerate(),
                &total,
                limits,
                qty,
                || true,
            );
            let split = |i: usize, n: &BigUint| [(i, n.clone()), (1 - i, &total.0 - n)];
            for starts in [&active, &reserve] {
                for pair in starts {
                    for (i, n) in pair.iter().enumerate() {
                        assert!(plans.iter().any(|p| p.as_slice() == split(i, n)));
                    }
                }
            }
            assert_eq!(plans.len(), 8);
            let replay = |plan: &[(usize, BigUint)]| {
                assert_eq!(plan.iter().map(|(_, n)| n).sum::<BigUint>(), total.0);
                // Only reset at order boundaries. A second fill sees the first
                // fill's updated sqrt price even when walking ExactOut backwards.
                let mut next = state.clone();
                let mut sum = BigUint::default();
                for (i, n) in plan {
                    let before = next[&common.pool_id]
                        .v3
                        .as_ref()
                        .unwrap()
                        .sqrt_price_x96
                        .clone();
                    let fixed = Amount(n.clone());
                    sum += match qty {
                        Quantity::Input => {
                            evaluate_path_with_funds(&mut next, &paths[*i], &fixed, funds)
                                .unwrap()
                                .0
                        }
                        Quantity::Output => {
                            evaluate_path(&mut next, &paths[*i], &fixed, funds)
                                .unwrap()
                                .amount_in
                                .0
                        }
                    };
                    assert_ne!(
                        next[&common.pool_id].v3.as_ref().unwrap().sqrt_price_x96,
                        before
                    );
                }
                sum
            };
            assert_eq!(selected.len(), 2);
            assert_eq!(replay(&selected), amount);
            let best = |a: BigUint, b: BigUint| match qty {
                Quantity::Input => a.max(b),
                Quantity::Output => a.min(b),
            };
            let score = |starts: &[[BigUint; 2]; 2]| {
                starts
                    .iter()
                    .flat_map(|pair| pair.iter().enumerate())
                    .map(|(i, n)| replay(&split(i, n)))
                    .reduce(best)
                    .unwrap()
            };
            let grid = (0..2)
                .flat_map(|i| (1..20u32).map(move |k| (i, k)))
                .map(|(i, k)| replay(&split(i, &(&total.0 * k / 20u32))))
                .chain((0..2).map(|i| replay(&[(i, total.0.clone())])))
                .reduce(best)
                .unwrap();
            let old = score(&reserve);
            let current = score(&active);
            eprintln!("shared {mode} suffix={suffix} mapped={mapped} active={current} reserve={old} grid={grid} selected={selected:?} amount={amount} evaluations={evaluations}");
            match qty {
                Quantity::Input => assert!(amount >= current && current > grid && current > old),
                Quantity::Output => assert!(amount <= current && current < grid && current < old),
            }
        }
    }
}
