use super::super::token_read;
use super::{bad, balance, json, Amount, Api, BalancePoint, Context, Result, Settlement, Value};

fn allowance_behavior(
    before: &Amount,
    after: &Amount,
    spent: &Amount,
    reverted: bool,
) -> Result<&'static str> {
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

impl Settlement {
    pub(super) async fn pool_audit(
        &self,
        api: &Api,
        context: &Context,
        before: BalancePoint<'_>,
        after: BalancePoint<'_>,
    ) -> Result<Value> {
        let swap = &self.swap;
        let account = |owner, spent: &Amount, received: &Amount| {
            let spent = spent.clone();
            let received = received.clone();
            async move {
                let (sell_before, sell_after, buy_before, buy_after) = tokio::try_join!(
                    balance(api, context, swap.sell, owner, before),
                    balance(api, context, swap.sell, owner, after),
                    balance(api, context, swap.buy, owner, before),
                    balance(api, context, swap.buy, owner, after),
                )?;
                if sell_after.0 != &sell_before.0 + &spent.0
                    || buy_before.0 != &buy_after.0 + &received.0
                {
                    return Err(bad());
                }
                Ok(json!({
                    "sell":{"before":sell_before,"after":sell_after},
                    "buy":{"before":buy_before,"after":buy_after},
                }))
            }
        };
        // A reverted receipt has no logs. Check both signed pools even then.
        let zero = Amount::zero();
        let reverted = self.legs.is_empty();
        let pool = |i: usize| {
            let owner = swap.pools[i];
            if reverted {
                return Ok(account(owner, &zero, &zero));
            }
            let leg = self
                .legs
                .get(i)
                .filter(|leg| leg.pool == owner)
                .ok_or_else(bad)?;
            Ok::<_, xone_domain::Error>(account(owner, &leg.spent, &leg.received))
        };
        let data = format!(
            "0xdd62ed3e{:0>64}{:0>64}",
            &swap.caller[2..],
            &swap.executor[2..]
        );
        let call = json!({"from":swap.caller,"to":swap.sell,"data":data,"gas":"0x30d40"});
        let (first, second, executor, initial, remaining) = tokio::try_join!(
            pool(0)?,
            pool(1)?,
            account(&swap.executor, &zero, &zero),
            token_read(api, &context.chain_key, call.clone(), before),
            token_read(api, &context.chain_key, call, after),
        )?;
        let behavior = allowance_behavior(&initial, &remaining, &self.spent, reverted)?;
        Ok(json!({
            "pools":{(swap.pools[0]):first,(swap.pools[1]):second},
            "executor":executor,
            "allowance":{"before":initial,"after":remaining,"behavior":behavior},
        }))
    }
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
