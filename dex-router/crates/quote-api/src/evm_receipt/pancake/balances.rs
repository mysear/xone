//! Transaction-local observations pinned to the reconciled execution block.
use super::super::{
    allowance, allowance_behavior, balance, settlement_balances, BalancePoint, Context,
};
use super::{bad, json, Amount, Api, Result, Swap, Value, CHAIN, ROUTER};

pub(super) struct Settlement {
    pub index: usize,
    pub last: bool,
    pub reverted: bool,
    pub spent: Amount,
    pub received: Amount,
    pub approval: Option<Amount>,
    pub fee: Amount,
}

struct Snapshot {
    nonce: u64,
    native: Amount,
    sell: Amount,
    buy: Amount,
    pool_sell: Amount,
    pool_buy: Amount,
    router_sell: Amount,
    router_buy: Amount,
}

impl Snapshot {
    fn summary(&self, allowance: &Amount) -> Value {
        json!({
            "nonce": self.nonce.to_string(), "native": self.native,
            "sell": self.sell, "buy": self.buy, "allowance": allowance,
            "poolSell": self.pool_sell, "poolBuy": self.pool_buy,
            "routerSell": self.router_sell, "routerBuy": self.router_buy,
        })
    }
}

async fn snapshot(
    api: &Api,
    context: &Context,
    pool: &str,
    point: BalancePoint<'_>,
    nonce: u64,
) -> Result<Snapshot> {
    let ((native, sell, buy), pool_sell, pool_buy, router_sell, router_buy) = tokio::try_join!(
        settlement_balances(api, context, point, nonce),
        balance(api, context, &context.sell_token, pool, point),
        balance(api, context, &context.buy_token, pool, point),
        balance(api, context, &context.sell_token, ROUTER, point),
        balance(api, context, &context.buy_token, ROUTER, point),
    )?;
    Ok(Snapshot {
        nonce,
        native,
        sell,
        buy,
        pool_sell,
        pool_buy,
        router_sell,
        router_buy,
    })
}

pub(super) async fn check(
    api: &Api,
    swap: &Swap,
    hash: &str,
    settlement: Settlement,
) -> Result<Value> {
    let context = Context {
        chain_key: CHAIN.into(),
        caller: swap.payer.clone(),
        recipient: swap.recipient.clone(),
        sell_token: swap.sell_token.clone(),
        buy_token: swap.buy_token.clone(),
        deadline_ms: 0,
        slippage_bps: 0,
    };
    let index = settlement.index;
    let start = BalancePoint::Transaction(hash, index);
    // Later swaps in the same block can touch every account we observe.
    let (end, after_point) = if settlement.last {
        (BalancePoint::Block(hash, None), "BLOCK_END")
    } else {
        (
            BalancePoint::Transaction(hash, index + 1),
            "NEXT_TRANSACTION",
        )
    };
    let next = swap.nonce.checked_add(1).ok_or_else(bad)?;
    let (before, after, (initial, remaining)) = tokio::try_join!(
        snapshot(api, &context, &swap.pool, start, swap.nonce),
        snapshot(api, &context, &swap.pool, end, next),
        allowance::read(api, &context, ROUTER, start, end),
    )?;
    if before.native.0 != &after.native.0 + &settlement.fee.0
        || before.sell.0 != &after.sell.0 + &settlement.spent.0
        || after.buy.0 != &before.buy.0 + &settlement.received.0
        || after.pool_sell.0 != &before.pool_sell.0 + &settlement.spent.0
        || before.pool_buy.0 != &after.pool_buy.0 + &settlement.received.0
        || before.router_sell != after.router_sell
        || before.router_buy != after.router_buy
        || settlement.approval.is_some_and(|value| value != remaining)
    {
        return Err(bad());
    }
    let behavior =
        allowance_behavior(&initial, &remaining, &settlement.spent, settlement.reverted)?;
    Ok(json!({
        "transactionIndex": index.to_string(),
        "afterPoint": after_point,
        "before": before.summary(&initial),
        "after": after.summary(&remaining),
        "allowanceBehavior": behavior,
    }))
}
