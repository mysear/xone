use xone_domain::{Amount, Pool};
use xone_protocol_math::exact_out::quote_exact_out;
use xone_protocol_math::quote_exact_in;
#[test]
fn executed_primary_contracts_match_amounts_and_post_balances() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut count = 0;
    for c in file["cases"].as_array().unwrap() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        let input: Amount = c["input"].as_str().unwrap().parse().unwrap();
        let result = quote_exact_in(&p, &input, c["zero_for_one"].as_bool().unwrap());
        let expected = &c["expected"];
        if expected["reverted"].as_bool() == Some(true) {
            assert!(
                result.is_err(),
                "{} case {} should revert",
                p.protocol,
                count
            );
        } else {
            let amount = expected["amount_out"].as_str().unwrap();
            if amount == "0" {
                assert!(
                    result.is_err(),
                    "zero output must not be returned as a route"
                );
            } else {
                let q = result.unwrap_or_else(|e| {
                    panic!("{} case {} input {}: {}", p.protocol, count, input, e.0)
                });
                assert_eq!(
                    q.amount_out.to_string(),
                    amount,
                    "{} case {} output",
                    p.protocol,
                    count
                );
                assert_eq!(
                    q.next_pool.reserve0.to_string(),
                    expected["next_balances"][0].as_str().unwrap(),
                    "case {} raw balance0",
                    count
                );
                assert_eq!(
                    q.next_pool.reserve1.to_string(),
                    expected["next_balances"][1].as_str().unwrap(),
                    "case {} raw balance1",
                    count
                );
                assert_eq!(q.consumed_in, input);
                assert_eq!(q.remaining_in, Amount::zero());
            }
        }
        count += 1;
    }
    assert_eq!(count, 180);
}

#[test]
fn curve_plain2_exact_out_matches_original_positive_exchanges() {
    let file: serde_json::Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    let mut checked = 0;
    for case in file["cases"].as_array().unwrap() {
        if case["pool"]["protocol"] != "curve-plain2-basic" {
            continue;
        }
        let expected = &case["expected"];
        let Some(amount_out) = expected["amount_out"]
            .as_str()
            .filter(|amount| *amount != "0")
        else {
            continue;
        };
        let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let target: Amount = amount_out.parse().unwrap();
        let input: Amount = case["input"].as_str().unwrap().parse().unwrap();
        let direction = case["zero_for_one"].as_bool().unwrap();
        let quote = quote_exact_out(&pool, &target, direction).unwrap();
        assert_eq!(quote.amount_out, target);
        assert!(quote.amount_in <= input);
        assert!(quote_exact_in(
            &pool,
            &Amount::checked(&quote.amount_in.0 - 1u8).unwrap(),
            direction
        )
        .map_or_else(|_| true, |previous| previous.amount_out < target));
        let replay = quote_exact_in(&pool, &quote.amount_in, direction).unwrap();
        assert_eq!(quote.next_pool.reserve0, replay.next_pool.reserve0);
        assert_eq!(quote.next_pool.reserve1, replay.next_pool.reserve1);
        let input_saved = &input.0 - &quote.amount_in.0;
        let (next_in, next_out, source_in, source_out) = if direction {
            (&quote.next_pool.reserve0, &quote.next_pool.reserve1, 0, 1)
        } else {
            (&quote.next_pool.reserve1, &quote.next_pool.reserve0, 1, 0)
        };
        assert_eq!(
            (&next_in.0 + input_saved).to_string(),
            expected["next_balances"][source_in]
        );
        let original_out: Amount = expected["next_balances"][source_out]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        if quote.amount_in == input {
            assert_eq!(*next_out, original_out);
        } else {
            // The same raw output can span adjacent inputs with different admin fees.
            assert!(next_out >= &original_out);
        }
        checked += 1;
    }
    assert_eq!(checked, 30);
}
