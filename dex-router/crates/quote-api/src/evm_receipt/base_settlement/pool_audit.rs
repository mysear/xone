use super::super::{allowance, allowance_behavior};
use super::{bad, balance, json, Amount, Api, BalancePoint, Context, Result, Settlement, Value};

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
        // A reverted receipt has no logs. Check every signed pool even then.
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
        let checks = (0..swap.pools.len())
            .map(pool)
            .collect::<Result<Vec<_>>>()?;
        let (balances, executor, (initial, remaining)) = tokio::try_join!(
            futures_util::future::try_join_all(checks),
            account(&swap.executor, &zero, &zero),
            allowance::read(api, context, &swap.executor, before, after),
        )?;
        let behavior = allowance_behavior(&initial, &remaining, &self.spent, reverted)?;
        let pools: std::collections::BTreeMap<_, _> =
            swap.pools.iter().copied().zip(balances).collect();
        Ok(json!({
            "pools":pools,
            "executor":executor,
            "allowance":{"before":initial,"after":remaining,"behavior":behavior},
        }))
    }
}
