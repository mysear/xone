//! Independently observe the transaction boundaries at one canonical hash.
//! Even under SAE these reads refer to the execution block, not the later
//! header committing a window of receipts. They are not account proofs.
use super::super::{
    allowance, allowance_behavior, balance, settlement_balances, Amount, BalancePoint, Context,
};
use super::{err, json, quantity_u64, Api, Result, Value, CHAIN, MISMATCH};
use futures_util::future::try_join_all;
use xone_simulation::lfj_settlement::receipt_accounts;

pub(super) async fn check(
    api: &Api,
    block: &Value,
    receipt: &Value,
    binding: &Value,
    settlement: &Value,
    check_allowance: bool,
) -> Result<Value> {
    let bad = || err(MISMATCH);
    let hash = block["hash"].as_str().ok_or_else(bad)?;
    let index = usize::try_from(quantity_u64(&receipt["transactionIndex"])?).map_err(|_| bad())?;
    let count = block["transactions"].as_array().ok_or_else(bad)?.len();
    if index >= count {
        return Err(bad());
    }
    let before = BalancePoint::Transaction(hash, index);
    let after = if index + 1 == count {
        BalancePoint::Block(hash, None)
    } else {
        BalancePoint::Transaction(hash, index + 1)
    };
    let nonce = settlement["nonce"]
        .as_str()
        .ok_or_else(bad)?
        .parse::<u64>()
        .map_err(|_| bad())?;
    let next = nonce.checked_add(1).ok_or_else(bad)?;
    let accounts = receipt_accounts(binding).map_err(|_| bad())?;
    let context = Context {
        chain_key: CHAIN.into(),
        caller: accounts.caller,
        recipient: accounts.recipient,
        sell_token: accounts.sell.into(),
        buy_token: accounts.buy.into(),
        // Balance calls only use the account and asset identities.
        deadline_ms: 0,
        slippage_bps: 0,
    };
    let context = &context;
    let amount =
        |key: &str| -> Result<Amount> { settlement[key].as_str().ok_or_else(bad)?.parse() };
    let spent = amount("spent")?;
    let received = amount("received")?;
    let fee = amount("nativeFee")?;
    let mut changes = vec![
        (accounts.sell, accounts.first, true, spent.clone()),
        (accounts.buy, accounts.last, false, received.clone()),
    ];
    if let Some(mid) = accounts.intermediate {
        // The executor must keep its original balance. Only the caller
        // receives the excess of first-hop delivery over second-hop input.
        changes.extend([
            (mid, accounts.first, false, amount("intermediateDelivered")?),
            (mid, accounts.last, true, amount("intermediateSpent")?),
            (
                mid,
                context.caller.as_str(),
                true,
                amount("intermediateSurplus")?,
            ),
            (mid, accounts.executor.as_str(), true, Amount::zero()),
        ]);
    }
    let mut reads = Vec::with_capacity(changes.len());
    for (token, owner, credit, delta) in changes {
        reads.push(async move {
            let (start, end) = tokio::try_join!(
                balance(api, context, token, owner, before),
                balance(api, context, token, owner, after),
            )?;
            let (high, low) = if credit {
                (&end, &start)
            } else {
                (&start, &end)
            };
            if high.0 != &low.0 + &delta.0 {
                return Err(bad());
            }
            Ok::<_, xone_domain::Error>((token, owner, start, end))
        });
    }
    let ((native0, sell0, buy0), (native1, sell1, buy1), extra) = tokio::try_join!(
        settlement_balances(api, context, before, nonce),
        settlement_balances(api, context, after, next),
        try_join_all(reads),
    )?;
    if native0.0 != &native1.0 + &fee.0
        || sell0.0 != &sell1.0 + &spent.0
        || buy1.0 != &buy0.0 + &received.0
    {
        return Err(bad());
    }
    let mut tokens = json!({});
    tokens[accounts.sell][&context.caller] = json!({"before":sell0, "after":sell1});
    tokens[accounts.buy][&context.recipient] = json!({"before":buy0, "after":buy1});
    for (token, owner, start, end) in extra {
        tokens[token][owner] = json!({"before":start, "after":end});
    }
    let mut result = json!({
        "payerNativeBefore":native0, "payerNativeAfter":native1,
        "nonceBefore":nonce, "nonceAfter":next,
        "callerSellBefore":sell0, "callerSellAfter":sell1,
        "recipientBuyBefore":buy0, "recipientBuyAfter":buy1,
        "tokens":tokens,
    });
    if check_allowance {
        let (initial, remaining) =
            allowance::read(api, context, &accounts.executor, before, after).await?;
        let behavior = allowance_behavior(
            &initial,
            &remaining,
            &spent,
            settlement["status"] == "REVERTED",
        )?;
        result["allowance"] = json!({
            "token":accounts.sell, "owner":context.caller, "spender":accounts.executor,
            "before":initial, "after":remaining, "behavior":behavior,
        });
    }
    Ok(result)
}
