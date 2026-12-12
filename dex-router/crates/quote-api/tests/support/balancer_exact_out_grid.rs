//! Verify the original four-part callback grid and the HTTP winner without
//! invoking the path search, allocation solver or their swap dispatch.
use num_bigint::BigUint;
use num_traits::Zero;
use serde_json::Value;
use std::collections::BTreeSet;
use xone_domain::Pool;
use xone_protocol_math::{balancer_composable, balancer_multi, balancer_stable};
use xone_routing::exact_out::ExactOutPathQuote;

fn atoms(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}

fn given_out(p: &Pool, i: usize, j: usize, out: &BigUint) -> (BigUint, Vec<BigUint>) {
    let fee = BigUint::from(p.fee_numerator);
    if p.protocol == "balancer-v2-stable2" {
        assert_eq!((i, j), (0, 1));
        let s = p.stable.as_ref().unwrap();
        let q = balancer_stable::quote_exact_out(
            [&p.reserve0.0, &p.reserve1.0],
            &s.amplification.0,
            [&s.rate0.0, &s.rate1.0],
            &fee,
            out,
            true,
        )
        .unwrap();
        return (q.amount_in, q.next_balances.into());
    }
    let s = p.multi_asset.as_ref().unwrap();
    let balances: Vec<_> = s.assets.iter().map(|a| a.balance.0.clone()).collect();
    let scales: Vec<_> = s.assets.iter().map(|a| a.scaling.0.clone()).collect();
    let weights: Vec<_> = s.weights.iter().map(|w| w.0.clone()).collect();
    let q = match p.protocol.as_str() {
        "balancer-v2-composable-regular" => {
            let bpt = s.assets.iter().position(|a| a.token == p.pool_id).unwrap();
            let q = balancer_composable::quote_exact_out(
                &balances,
                &s.amplification.0,
                &scales,
                &fee,
                out,
                i,
                j,
                bpt,
            )
            .unwrap();
            return (q.amount_in, q.next_balances);
        }
        "balancer-v2-weighted-multi" => {
            balancer_multi::quote_exact_out(&balances, &weights, &scales, &fee, out, i, j)
        }
        "balancer-v2-managed-snapshot" => balancer_multi::quote_managed_snapshot_exact_out(
            &balances,
            &weights,
            &scales,
            &fee,
            out,
            i,
            j,
            &balancer_multi::ManagedSwapGuards {
                swaps_enabled: true,
                protocol_swap_fee: BigUint::zero(),
                management_swap_fee: BigUint::zero(),
            },
        ),
        other => panic!("unexpected Balancer grid profile {other}"),
    }
    .unwrap();
    (q.amount_in, q.next_balances)
}

pub fn check(grid: &Value, pools: &[Pool], pair: &[String], q: &Value) {
    assert_eq!(pools.len(), 2);
    let i = grid["i"].as_u64().unwrap() as usize;
    let j = grid["j"].as_u64().unwrap() as usize;
    let target = atoms(&grid["target"]);
    let rows = grid["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    let mut original = Vec::new();
    for (part, row) in rows.iter().enumerate() {
        let mut outputs = [BigUint::zero(), BigUint::zero()];
        let mut cost = BigUint::zero();
        for leg in row["proposals"].as_array().unwrap() {
            let index = pools
                .iter()
                .position(|p| p.pool_id == leg["pool"]["pool_id"])
                .unwrap();
            assert!(outputs[index].is_zero());
            outputs[index] = atoms(&leg["target"]);
            let (input, next) = given_out(&pools[index], i, j, &outputs[index]);
            assert_eq!(input, atoms(&leg["expected"]["amount_in"]));
            assert_eq!(
                next,
                leg["expected"]["next_balances"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(atoms)
                    .collect::<Vec<_>>()
            );
            cost += input;
        }
        assert_eq!(outputs[0], &target * part / 4u8);
        assert_eq!(&outputs[0] + &outputs[1], target);
        assert_eq!(cost, atoms(&row["requiredInput"]));
        original.push(cost);
    }
    let best = original.iter().min().unwrap();
    assert_eq!(*best, atoms(&grid["bestRequiredInput"]));

    // These funded Balancer profiles permit one hop per leg. Distinct pool
    // IDs guarantee that each swap starts at the archived balances.
    let routes: Vec<ExactOutPathQuote> = serde_json::from_value(q["routes"].clone()).unwrap();
    let mut used = BTreeSet::new();
    let (mut sold, mut bought) = (BigUint::zero(), BigUint::zero());
    let mut outside = false;
    for route in routes {
        assert_eq!(route.edges.len(), 1);
        let edge = &route.edges[0];
        let pool = pools.iter().find(|p| p.pool_id == edge.pool_id).unwrap();
        assert!(used.insert(&pool.pool_id));
        assert_eq!(pool.protocol, edge.protocol);
        assert_eq!(super::tokens(pool, i, j), pair);
        assert_eq!(route.tokens, pair);
        assert_eq!(edge.to, pair[1]);
        assert_eq!(
            edge.from_token.as_ref(),
            pool.multi_asset.as_ref().map(|_| &pair[0])
        );
        assert_eq!(edge.zero_for_one, (i, j) == (0, 1));
        assert_eq!(route.output_target(), &route.amount_out);
        assert!(!route.amount_out.0.is_zero());
        let (input, _) = given_out(pool, i, j, &route.amount_out.0);
        assert_eq!(input, route.amount_in.0);
        assert_eq!(route.amounts, [route.amount_in, route.amount_out.clone()]);
        outside |= !((&route.amount_out.0 * 4u8) % &target).is_zero();
        sold += input;
        bought += route.amount_out.0;
    }
    assert_eq!(bought, target);
    assert_eq!(q["grossBuyAmount"], grid["target"]);
    assert_eq!(q["outputSurplus"], "0");
    assert_eq!(q["refund"], "0");
    for key in ["requiredSellAmount", "consumedIn", "maxSellAmount"] {
        assert_eq!(sold, atoms(&q[key]), "{key}");
    }
    assert_eq!(
        &sold + atoms(&q["unusedInputBudget"]),
        atoms(&q["inputBudget"])
    );
    let allocation = &q["quality"]["allocationSearch"];
    assert_eq!(allocation["gridParts"], 4);
    assert_eq!(allocation["selectedOutsideGrid"] == true, outside);
    if outside {
        assert!(allocation["offGridEvaluations"].as_u64().unwrap() > 0);
        assert!(&sold < best);
    } else {
        assert_eq!(&sold, best);
    }
    if let Some(dir) = std::env::var_os("XONE_BALANCER_GRID_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("{}.json", xone_domain::hash(grid).unwrap());
        let output = std::fs::File::create_new(std::path::Path::new(&dir).join(name)).unwrap();
        serde_json::to_writer(output, q).unwrap();
    }
}
