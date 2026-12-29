use xone_domain::{Amount, Pool};
use xone_optimizer::exact_out::{evaluate_allocation, ExactOutProposal};
use xone_routing::{Edge, Funds};

fn curve_pool() -> Pool {
    let fixture: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut raw = fixture["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["pool"]["protocol"] == "curve-plain2-basic")
        .unwrap()["pool"]
        .clone();
    raw["pool_id"] = "0x0000000000000000000000000000000000000a01".into();
    raw["token0"] = "0x00000000000000000000000000000000000000a1".into();
    raw["token1"] = "0x00000000000000000000000000000000000000a2".into();
    raw["reserve0"] = "1000000000000".into();
    raw["reserve1"] = "1000000000000000000000000".into();
    raw["stable"]["rate0"] = "1000000000000000000000000000000".into();
    raw["stable"]["rate1"] = "1000000000000000000".into();
    serde_json::from_value(raw).unwrap()
}

fn edge(pool: &Pool) -> Edge {
    Edge {
        orca_two_hop: false,
        pool_id: pool.pool_id.clone(),
        protocol: pool.protocol.clone(),
        zero_for_one: true,
        to: pool.token1.clone(),
        from_token: None,
    }
}

fn funds() -> Funds<'static> {
    Funds {
        sender: "0x000000000000000000000000000000000000dead",
        recipient: "0x000000000000000000000000000000000000beef",
    }
}

#[test]
fn curve_exact_out_allocation_keeps_target_and_actual_surplus() {
    let pool = curve_pool();
    let input: Amount = "1000000".parse().unwrap();
    let actual = xone_protocol_math::quote_exact_in(&pool, &input, true)
        .unwrap()
        .amount_out;
    let target = Amount(&actual.0 - 1u8);
    let proposal = ExactOutProposal {
        edges: vec![edge(&pool)],
        amount_out: target.clone(),
    };
    let allocation = evaluate_allocation(
        std::slice::from_ref(&pool),
        &[proposal],
        &target,
        &"1000000000000000000000000000000000".parse().unwrap(),
        funds(),
    )
    .unwrap();
    assert_eq!(allocation.target_output, target);
    assert!(allocation.gross_output() > &target);
    assert_eq!(allocation.routes.len(), 1);
    assert_eq!(allocation.routes[0].target_output, Some(target));
    assert!(allocation.intermediate_surplus().unwrap().is_empty());
    assert_eq!(
        allocation.gross_output().0.clone(),
        allocation.routes[0].amount_out.0.clone()
    );
}

#[test]
fn curve_exact_out_allocation_replays_shared_pool_in_order() {
    let pool = curve_pool();
    let input: Amount = "1000000".parse().unwrap();
    let first_out = xone_protocol_math::quote_exact_in(&pool, &input, true)
        .unwrap()
        .amount_out;
    let first_target = Amount(&first_out.0 - 1u8);
    let second_target = Amount(&first_target.0 / 2u8);
    let proposal = |target: Amount| ExactOutProposal {
        edges: vec![edge(&pool)],
        amount_out: target,
    };
    let total = Amount(&first_target.0 + &second_target.0);
    let allocation = evaluate_allocation(
        std::slice::from_ref(&pool),
        &[proposal(first_target.clone()), proposal(second_target.clone())],
        &total,
        &"1000000000000000000000000000000000".parse().unwrap(),
        funds(),
    )
    .unwrap();
    assert_eq!(allocation.target_output, total);
    assert_eq!(allocation.routes.len(), 2);
    assert!(allocation.routes.iter().all(|r| r.amount_out >= *r.output_target()));
    assert!(allocation.required_input > Amount::zero());
}

#[test]
fn curve_exact_out_split_legs_conserve_target_and_gross_output() {
    let first = curve_pool();
    let mut second = curve_pool();
    second.pool_id = "0x0000000000000000000000000000000000000a02".into();
    let total_input: Amount = "1000000".parse().unwrap();
    let total = xone_protocol_math::quote_exact_in(&first, &total_input, true)
        .unwrap()
        .amount_out;
    let left = Amount(&total.0 / 2u8);
    let right = Amount(&total.0 - &left.0);
    let allocation = evaluate_allocation(
        &[first.clone(), second.clone()],
        &[
            ExactOutProposal { edges: vec![edge(&first)], amount_out: left.clone() },
            ExactOutProposal { edges: vec![edge(&second)], amount_out: right.clone() },
        ],
        &total,
        &"1000000000000000000000000000000000".parse().unwrap(),
        funds(),
    )
    .unwrap();
    assert_eq!(allocation.target_output, total);
    assert_eq!(allocation.routes.len(), 2);
    assert_eq!(
        allocation.routes.iter().map(|r| r.output_target().0.clone()).sum::<num_bigint::BigUint>(),
        total.0
    );
    assert!(allocation.gross_output() >= &allocation.target_output);
}

#[test]
fn shared_v2_skips_routes_with_target_output_for_the_ordinary_path() {
    let pool = curve_pool();
    let input: Amount = "1000000".parse().unwrap();
    let actual = xone_protocol_math::quote_exact_in(&pool, &input, true)
        .unwrap()
        .amount_out;
    let target = Amount(&actual.0 - 1u8);
    let proposal = ExactOutProposal {
        edges: vec![edge(&pool)],
        amount_out: target.clone(),
    };
    let mut allocation = evaluate_allocation(
        std::slice::from_ref(&pool),
        &[proposal],
        &target,
        &"1000000000000000000000000000000000".parse().unwrap(),
        funds(),
    )
    .unwrap();
    allocation.routes.push(allocation.routes[0].clone());
    assert!(
        xone_optimizer::shared_v2::quote_prefix_exact_out(
            std::slice::from_ref(&pool),
            &allocation,
            funds(),
        )
        .is_none()
    );
    assert!(allocation.routes.iter().any(|route| route.target_output.is_some()));
}
