use super::{err, json, token_read, Amount, Api, BalancePoint, Context, Result};

pub(super) fn call(owner: &str, token: &str, executor: &str) -> serde_json::Value {
    let data = format!("0xdd62ed3e{:0>64}{:0>64}", &owner[2..], &executor[2..]);
    json!({"from":owner,"to":token,"data":data,"gas":"0x30d40"})
}

pub(super) async fn read(
    api: &Api,
    context: &Context,
    executor: &str,
    before: BalancePoint<'_>,
    after: BalancePoint<'_>,
) -> Result<(Amount, Amount)> {
    let call = call(&context.caller, &context.sell_token, executor);
    tokio::try_join!(
        token_read(api, &context.chain_key, call.clone(), before),
        token_read(api, &context.chain_key, call, after),
    )
}

pub(crate) fn allowance_behavior(
    before: &Amount,
    after: &Amount,
    spent: &Amount,
    reverted: bool,
) -> Result<&'static str> {
    let bad = || err("EVM_NODE_RECEIPT_MISMATCH");
    if reverted {
        return (before == after)
            .then_some("REVERTED_UNCHANGED")
            .ok_or_else(bad);
    }
    if before.0 == &after.0 + &spent.0 {
        return Ok("DECREMENTED");
    }
    if before == after && before == &Amount::from_be_bytes(&[0xff; 32])? {
        return Ok("UNLIMITED_UNCHANGED");
    }
    Err(bad())
}

#[test]
fn allowance_requires_exact_charge_or_preserved_max_on_success() {
    let amount = |n: u64| Amount(n.into());
    let max = Amount::from_be_bytes(&[0xff; 32]).unwrap();
    let check = |a: &Amount, b: &Amount| allowance_behavior(a, b, &amount(2), false);
    assert_eq!(check(&amount(2), &amount(0)).unwrap(), "DECREMENTED");
    assert!(check(&amount(1), &amount(0)).is_err());
    assert!(check(&amount(5), &amount(5)).is_err());
    assert_eq!(check(&max, &max).unwrap(), "UNLIMITED_UNCHANGED");
    assert_eq!(check(&max, &Amount(&max.0 - 2u64)).unwrap(), "DECREMENTED");
    assert!(check(&max, &Amount(&max.0 - 1u64)).is_err());
    assert_eq!(
        allowance_behavior(&max, &max, &amount(0), true).unwrap(),
        "REVERTED_UNCHANGED"
    );
    assert!(allowance_behavior(&amount(1), &amount(0), &amount(0), true).is_err());
}
