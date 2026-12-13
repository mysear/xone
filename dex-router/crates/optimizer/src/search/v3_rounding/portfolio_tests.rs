use super::tests::pool;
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

// Two direct fee tiers compete with a two-hop route via a third token.
// Each path can fill the whole order without crossing a tick. Only the
// expensive direct pool has a large liquidity increase outside that band.
fn portfolio() -> [Pool; 4] {
    let mut pools = [pool(3000), pool(500), pool(500), pool(500)];
    let bridge = "0x0155555555555555555555555555555555555555";
    pools[2].token1 = bridge.into();
    pools[3].token0 = bridge.into();
    for (i, p) in pools.iter_mut().enumerate() {
        p.pool_id = format!("0x{:040x}", i + 10);
        let state = p.v3.as_mut().unwrap();
        let depth = [
            1_000_000_000_000u64,
            3_700_000_000_000,
            2_200_000_000_000,
            2_200_000_000_000,
        ][i];
        state.liquidity = Amount(depth.into());
        if i == 0 {
            for tick in &mut state.ticks {
                tick.liquidity_gross = "99000000000000".parse().unwrap();
                tick.liquidity_net =
                    (i64::from(tick.tick.signum()) * 99_000_000_000_000).to_string();
            }
        }
    }
    pools
}

#[test]
fn asymmetric_hops_must_compose_in_execution_order_even_for_exact_out() {
    use xone_protocol_math::v3::{quote_exact_in, quote_exact_out};
    let [direct, _, mut a, mut b] = portfolio();
    b.fee_numerator = 3000;
    b.v3 = pool(3000).v3.take();
    for (hop, tick, depth) in [
        (&mut a, 360, 2_000_000_000_000u64),
        (&mut b, -360, 7_000_000_000_000),
    ] {
        let state = hop.v3.as_mut().unwrap();
        state.tick = tick;
        state.sqrt_price_x96 = Amount(xone_domain::v3::sqrt_ratio_at_tick(tick).unwrap());
        state.liquidity = Amount(depth.into());
        state.validate().unwrap();
    }
    let pools = [direct, a, b];
    // Swap the two pricing functions, preserving the path's token continuity.
    // A reversed composition bug would exchange the two proposed splits.
    let mut reversed = pools.clone();
    let [_, first, second] = &mut reversed;
    std::mem::swap(&mut first.v3, &mut second.v3);
    std::mem::swap(&mut first.fee_numerator, &mut second.fee_numerator);
    let [x, y, z] = pools.each_ref().map(|p| Edge {
        orca_two_hop: false,
        from_token: None,
        protocol: p.protocol.clone(),
        pool_id: p.pool_id.clone(),
        zero_for_one: true,
        to: p.token1.clone(),
    });
    let paths = [vec![x], vec![y, z]];
    let total = Amount(20_000_000_000u64.into());
    let limits = OptimizationLimits {
        parts: 20,
        max_splits: 2,
        max_evaluations: 16,
    };
    for quantity in [Quantity::Input, Quantity::Output] {
        let split = |state: &[Pool]| {
            let plans = off_grid_proposals(
                state,
                paths.iter().map(Vec::as_slice).enumerate(),
                &total,
                limits,
                quantity,
                || true,
            );
            Amount(plans[0][0].1.clone())
        };
        let ordered = split(&pools);
        let inverted = split(&reversed);
        assert_ne!(ordered, inverted);
        // Both proposals compete on the original pools. Check actual integer
        // hop results independently of the continuous allocation model.
        let replay = |direct: &Amount| {
            let via = Amount(&total.0 - &direct.0);
            match quantity {
                Quantity::Input => {
                    let out = |i: usize, n: &Amount| {
                        quote_exact_in(&pools[i], n, true).unwrap().amount_out
                    };
                    out(0, direct).0 + out(2, &out(1, &via)).0
                }
                Quantity::Output => {
                    let input = |i: usize, n: &Amount| {
                        quote_exact_out(&pools[i], n, true).unwrap().consumed_in
                    };
                    input(0, direct).0 + input(1, &input(2, &via)).0
                }
            }
        };
        let actual = replay(&ordered);
        let wrong = replay(&inverted);
        match quantity {
            Quantity::Input => assert!(actual > wrong, "ExactIn ordered={actual} inverted={wrong}"),
            Quantity::Output => {
                assert!(actual < wrong, "ExactOut ordered={actual} inverted={wrong}")
            }
        }
    }
}

#[test]
fn three_routes_replay_active_allocations_against_every_twenty_part_split() {
    let pools = portfolio();
    let index = PoolIndex::new(&pools).unwrap();
    let state = pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect::<BTreeMap<_, _>>();
    let total = Amount(20_000_000_000u64.into());
    let cap = Amount(21_000_000_000u64.into());
    let limits = OptimizationLimits {
        parts: 20,
        max_splits: 3,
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
    for zero in [true, false] {
        let [a, b, c, d] = pools.each_ref().map(|p| Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: p.protocol.clone(),
            pool_id: p.pool_id.clone(),
            zero_for_one: zero,
            to: if zero { &p.token1 } else { &p.token0 }.clone(),
        });
        let edges = [vec![a], vec![b], if zero { vec![c, d] } else { vec![d, c] }];
        let paths = || edges.iter().map(Vec::as_slice);
        let outputs = edges
            .each_ref()
            .map(|path| evaluate_path(&mut state.clone(), path, &total, funds).unwrap());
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
            sell.allocation
                .routes
                .iter()
                .map(|r| &r.amount_in.0)
                .sum::<BigUint>(),
            total.0
        );
        assert_eq!(
            buy.allocation
                .routes
                .iter()
                .map(|r| &r.amount_out.0)
                .sum::<BigUint>(),
            total.0
        );
        assert_eq!(
            &buy.allocation.required_input.0 + &buy.allocation.unused_input_budget.0,
            cap.0
        );
        for (quantity, mode, selected, evaluations) in [
            (
                Quantity::Input,
                "ExactIn",
                sell.allocation.gross_buy_amount.0,
                sell.evaluations,
            ),
            (
                Quantity::Output,
                "ExactOut",
                buy.allocation.required_input.0,
                buy.evaluations,
            ),
        ] {
            assert!(evaluations <= limits.max_evaluations);
            let plans = off_grid_proposals(
                &pools,
                paths().enumerate(),
                &total,
                limits,
                quantity,
                || true,
            );
            let fallback =
                index
                    .reserve_split_proposals(paths(), &total, quantity, limits.max_splits, || true);
            assert!(plans.contains(&fallback[0]));
            assert_eq!(plans[0].len(), 3);
            assert!(plans.iter().filter(|p| !fallback.contains(p)).count() <= 2);
            for plan in &plans {
                assert_eq!(plan.iter().map(|(_, n)| n).sum::<BigUint>(), total.0);
                assert!(plan.windows(2).all(|pair| pair[0].0 < pair[1].0));
            }
            let leg = |i: usize, n: &BigUint| {
                let amount = Amount(n.clone());
                match quantity {
                    Quantity::Input => {
                        evaluate_path_with_funds(&mut state.clone(), &edges[i], &amount, funds)
                            .unwrap()
                            .0
                    }
                    Quantity::Output => {
                        evaluate_path(&mut state.clone(), &edges[i], &amount, funds)
                            .unwrap()
                            .amount_in
                            .0
                    }
                }
            };
            let replay =
                |plan: &[(usize, BigUint)]| plan.iter().map(|(i, n)| leg(*i, n)).sum::<BigUint>();
            let active = replay(&plans[0]);
            let reserve = replay(&fallback[0]);
            // These paths have disjoint physical pools. Price each size once,
            // then enumerate all 231 allocations including single-path fills.
            let rows = [0, 1, 2].map(|i| {
                let mut values = vec![BigUint::default()];
                values.extend((1..=20u32).map(|part| leg(i, &(&total.0 * part / 20u32))));
                values
            });
            let grid = (0usize..=20)
                .flat_map(|i| (0..=20 - i).map(move |j| (i, j)))
                .map(|(i, j)| &rows[0][i] + &rows[1][j] + &rows[2][20 - i - j]);
            let best = match quantity {
                Quantity::Input => grid.max().unwrap(),
                Quantity::Output => grid.min().unwrap(),
            };
            eprintln!("{mode} zero_for_one={zero} split={:?} active={active} reserve={reserve} grid={best} selected={selected} evaluations={evaluations}", plans[0]);
            match quantity {
                Quantity::Input => assert!(selected >= active && active > reserve && active > best),
                Quantity::Output => {
                    assert!(selected <= active && active < reserve && active < best)
                }
            }
        }
    }
}
