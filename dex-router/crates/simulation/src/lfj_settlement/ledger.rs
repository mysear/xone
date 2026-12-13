//! Build one shared ledger for the block. A payout may fund a later order,
//! and a reverted order still consumes its nonce and native execution fee.
use super::mixed::{LFJ, UNI};
use super::{bad, decimal, evm_native_cost, Amount, Execution, Result, Value, PAIR, USDC, WAVAX};
use std::collections::BTreeMap;

const BTC: &str = "0x152b9d0fdc40c096757f570a51e494bd4b943e50";
const USDT: &str = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
enum Slot<'a> {
    Nonce(&'a str),
    Native(&'a str),
    Balance(&'a str, &'static str),
    // All orders use the same checked executor.
    Allowance(&'a str, &'static str),
}

use Slot::*;
type Ledger<'a> = BTreeMap<Slot<'a>, Amount>;

pub(super) struct Route {
    pub(super) sell: &'static str,
    pub(super) buy: &'static str,
    pub(super) first: &'static str,
    pub(super) last: &'static str,
}

pub(super) fn route(sell_x: bool, mixed: bool) -> Route {
    let (x, y, a, b) = if mixed {
        (BTC, USDT, LFJ, UNI)
    } else {
        (WAVAX, USDC, PAIR, PAIR)
    };
    if sell_x {
        Route {
            sell: x,
            buy: y,
            first: a,
            last: b,
        }
    } else {
        Route {
            sell: y,
            buy: x,
            first: b,
            last: a,
        }
    }
}

fn snapshot<'a>(executions: &'a [Execution], rows: &[Value], boundary: &str) -> Result<Ledger<'a>> {
    let mut ledger = Ledger::new();
    for (execution, row) in executions.iter().zip(rows) {
        let swap = &execution.swap;
        let payer = swap.tx.from.as_str();
        let Route {
            sell,
            buy,
            first,
            last,
        } = route(swap.sell_x, execution.intermediate.is_some());
        let mut project = |name: &str, slot: Slot<'a>| -> Result<()> {
            let amount = decimal(&row[boundary][name])?;
            if matches!(slot, Balance(PAIR | LFJ, _)) && amount.0.bits() > 128 {
                return Err(bad());
            }
            if ledger
                .get(&slot)
                .is_some_and(|previous| previous != &amount)
            {
                return Err(bad());
            }
            ledger.insert(slot, amount);
            Ok(())
        };
        project("nonce", Nonce(payer))?;
        project("native", Native(payer))?;
        project("payerSell", Balance(payer, sell))?;
        project("recipientBuy", Balance(&swap.recipient, buy))?;
        project("allowance", Allowance(payer, sell))?;
        if execution.intermediate.is_some() {
            project("payerMid", Balance(payer, USDC))?;
            project("executorMid", Balance(&swap.tx.to, USDC))?;
            project("firstSell", Balance(first, sell))?;
            project("firstMid", Balance(first, USDC))?;
            project("secondMid", Balance(last, USDC))?;
            project("secondBuy", Balance(last, buy))?;
        } else {
            project("poolSell", Balance(first, sell))?;
            project("poolBuy", Balance(last, buy))?;
        }
    }
    Ok(ledger)
}

fn transfer<'a>(
    ledger: &mut Ledger<'a>,
    from: &'a str,
    to: &'a str,
    asset: &'static str,
    amount: &Amount,
) -> Result<()> {
    let debit = ledger.get_mut(&Balance(from, asset)).ok_or_else(bad)?;
    if *debit < *amount {
        return Err(bad());
    }
    debit.0 -= &amount.0;
    let credit = ledger.get_mut(&Balance(to, asset)).ok_or_else(bad)?;
    *credit = Amount::checked(&credit.0 + &amount.0)?;
    if matches!(to, PAIR | LFJ) && credit.0.bits() > 128 {
        return Err(bad());
    }
    Ok(())
}

pub(super) fn reconcile(
    executions: &[Execution],
    rows: &[Value],
) -> Result<BTreeMap<String, [Amount; 2]>> {
    let before = snapshot(executions, rows, "before")?;
    let mut ledger = before.clone();
    let expected = snapshot(executions, rows, "after")?;
    for execution in executions {
        let swap = &execution.swap;
        let payer = swap.tx.from.as_str();
        let nonce = ledger.get_mut(&Nonce(payer)).ok_or_else(bad)?;
        if *nonce != Amount(execution.nonce.into()) {
            return Err(bad());
        }
        *nonce = Amount(execution.nonce.checked_add(1).ok_or_else(bad)?.into());
        let native = ledger.get_mut(&Native(payer)).ok_or_else(bad)?;
        evm_native_cost::validate_maximum_funding(&execution.cost, native)?;
        native.0 -= &execution.cost.execution_fee.0;
        if !execution.success {
            continue;
        }
        let Route {
            sell,
            buy,
            first,
            last,
        } = route(swap.sell_x, execution.intermediate.is_some());
        let allowance = ledger.get_mut(&Allowance(payer, sell)).ok_or_else(bad)?;
        if *allowance != swap.input {
            return Err(bad());
        }
        *allowance = Amount::zero();
        transfer(&mut ledger, payer, first, sell, &swap.input)?;
        if let Some(mid) = &execution.intermediate {
            let executor = swap.tx.to.as_str();
            transfer(&mut ledger, first, executor, USDC, &mid.delivered)?;
            transfer(&mut ledger, executor, last, USDC, &mid.spent)?;
            transfer(&mut ledger, executor, payer, USDC, &mid.surplus)?;
        }
        transfer(&mut ledger, last, &swap.recipient, buy, &swap.output)?;
    }
    if ledger != expected {
        return Err(bad());
    }
    before
        .into_iter()
        .map(|(slot, start)| {
            let key = xone_domain::hash(&("lfj-slot/1", slot))?;
            Ok((key, [start, ledger.remove(&slot).ok_or_else(bad)?]))
        })
        .collect()
}
