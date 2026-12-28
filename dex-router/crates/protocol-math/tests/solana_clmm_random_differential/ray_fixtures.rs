use serde_json::Value;
use std::collections::BTreeSet;
use xone_domain::{Amount, Pool};
use xone_protocol_math::{exact_out, quote_exact_in, Swap};

fn read(name: &str) -> Value {
    let path = format!("{}/../../test/contracts/{name}", env!("CARGO_MANIFEST_DIR"));
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn assert_case(
    pool: &Pool,
    input: &Amount,
    left: bool,
    exact_in: bool,
    expected: &Value,
) -> Option<Pool> {
    let before = pool.clone();
    let got = if exact_in {
        quote_exact_in(pool, input, left)
    } else {
        exact_out::quote_exact_out(pool, input, left).map(|q| Swap {
            amount_out: q.amount_out,
            consumed_in: q.amount_in,
            remaining_in: Amount::zero(),
            next_pool: q.next_pool,
        })
    };
    assert_eq!(pool, &before, "caller pool mutated");
    if expected.get("reverted").and_then(Value::as_bool) == Some(true) {
        assert!(got.is_err(), "expected rejection");
        return None;
    }
    let got = got.unwrap_or_else(|e| panic!("expected success, got {e}"));
    assert_eq!(
        got.amount_out.to_string(),
        expected
            .get("amount_out")
            .or_else(|| expected.get("actualOutput"))
            .unwrap()
            .as_str()
            .unwrap()
    );
    let ep = expected
        .get("next_pool")
        .or_else(|| expected.get("after"))
        .map(|v| serde_json::from_value::<Pool>(v.clone()).unwrap());
    if let Some(ep) = ep {
        assert_eq!(got.next_pool, ep, "complete post-pool");
        got.next_pool.validate().unwrap();
    }
    Some(got.next_pool)
}

#[test]
fn raydium_advanced_limit_order_complete_post_state() {
    let corpus = read("rayclmm-advanced-execution-bank.json");
    let list = corpus["cases"].as_array().unwrap();
    assert!(list.len() >= 160);
    let mut profiles = BTreeSet::new();
    let mut modes = BTreeSet::new();
    for c in list {
        let pool: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        profiles.insert(pool.protocol.clone());
        modes.insert((
            c["exactOut"].as_bool().unwrap(),
            c["zeroForOne"].as_bool().unwrap(),
        ));
        let (amount, exact_in) = if c["exactOut"].as_bool().unwrap() {
            (c["target"].as_str().unwrap().parse().unwrap(), false)
        } else {
            (c["sellAmount"].as_str().unwrap().parse().unwrap(), true)
        };
        let expected =
            serde_json::json!({"amount_out": c["actualOutput"], "next_pool": c["after"]});
        let actual = assert_case(
            &pool,
            &amount,
            c["zeroForOne"].as_bool().unwrap(),
            exact_in,
            &expected,
        )
        .expect("advanced case must pass");
        let reference =
            super::ray::quote(&pool, &amount, c["zeroForOne"].as_bool().unwrap(), exact_in)
                .unwrap_or_else(|e| panic!("independent limit-order reference rejected: {e}"));
        assert_eq!(reference.amount_out.to_string(), c["actualOutput"]);
        assert_eq!(reference.consumed_in.to_string(), c["requiredInput"]);
        assert_eq!(reference.remaining_in, Amount::zero());
        assert_eq!(reference.next_pool, actual);
    }
    assert_eq!(profiles.len(), 3);
    assert_eq!(modes.len(), 4);
    eprintln!(
        "rayclmm advanced limit orders: {} cases, profiles={profiles:?}",
        list.len()
    );
}

#[test]
fn raydium_dynamic_time_invariance_probes_match_post_state() {
    let corpus = read("rayclmm-dynamic-quotes.json");
    let probes = corpus["time_invariance_probes"].as_array().unwrap();
    assert_eq!(probes.len(), 8);
    for probe in probes {
        let input: Amount = probe["input"].as_str().unwrap().parse().unwrap();
        let left = probe["zero_for_one"].as_bool().unwrap();
        for (pool_key, expected_key) in [("pool", "expected"), ("later_pool", "later_expected")] {
            let pool: Pool = serde_json::from_value(probe[pool_key].clone()).unwrap();
            let expected = &probe[expected_key];
            assert_case(&pool, &input, left, true, expected)
                .unwrap_or_else(|| panic!("{} {pool_key} rejected", probe["name"]));
        }
    }
    eprintln!("rayclmm dynamic time probes: {}", probes.len() * 2);
}

#[test]
fn raydium_exact_out_step_vectors_match_independent_bigints() {
    let corpus = read("rayclmm-exact-out.json");
    let steps = corpus["steps"].as_array().unwrap();
    assert!(steps.len() >= 280);
    let mut ok = 0;
    let mut bad = 0;
    for row in steps {
        let r = &row["request"];
        let e = &row["response"];
        let got = xone_protocol_math::raydium_clmm::step_exact_out_with_fee(
            r["output"].as_str().unwrap().parse().unwrap(),
            r["fee"].as_u64().unwrap() as u32,
            r["liquidity"].as_str().unwrap().parse().unwrap(),
            r["price"].as_str().unwrap().parse().unwrap(),
            r["target_price"].as_str().unwrap().parse().unwrap(),
            r["zero_for_one"].as_bool().unwrap(),
            r["fee_on_input"].as_bool().unwrap(),
        );
        if e.get("reverted").and_then(Value::as_bool) == Some(true) {
            assert!(got.is_err(), "step rejection expected");
            bad += 1;
        } else {
            let got = got.unwrap_or_else(|err| panic!("step: {err}"));
            for (label, value) in [
                ("amount_in", got.amount_in.to_string()),
                ("amount_out", got.amount_out.to_string()),
                ("next_price", got.next_price.to_string()),
                ("fee_amount", got.fee_amount.to_string()),
            ] {
                assert_eq!(value, e[label].as_str().unwrap(), "{label}");
            }
            ok += 1;
        }
    }
    assert!(ok > 180 && bad > 50);
    eprintln!("ray exact-out steps: {ok} success, {bad} rejection");
}
