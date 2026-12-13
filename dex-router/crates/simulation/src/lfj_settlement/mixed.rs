use super::{
    bad, check_log, data, decimal, evm_native_cost, hash, intrinsic, json, number, swaps, text,
    Amount, Cursor, Execution, Leg, LfjFees, Result, Swap, Value,
};
use crate::op_transaction::authenticated_lfj_v3_call;
use revm::primitives::U256;
use xone_domain::v3;
use xone_execution_plan::lfj_v3::BoundSwap;
use xone_execution_preparation::evm_rpc::validate_lfj_v3_binding;

const LFJ: &str = "0x2d8c887a9b691f2b185d76cb3f7408163bc6717d";
const UNI: &str = "0x804226ca4edb38e7ef56d16d16e92dc3223347a0";

/// Reconcile a single signed LFJ/V3 order against a trusted fixed snapshot.
/// Both hops must match the quote even for ExactIn. Live ExactIn contracts
/// allow different fills down to minOut, which this replay does not attest.
pub fn reconcile_mixed(
    binding: &Value,
    fees: &LfjFees,
    signed: &str,
    observation: &Value,
) -> Result<Value> {
    check(binding, fees, signed, observation).map_err(|_| bad())
}

fn check(binding: &Value, fees: &LfjFees, signed: &str, row: &Value) -> Result<Value> {
    let bound: BoundSwap = serde_json::from_value(binding.clone()).map_err(|_| bad())?;
    let block = &row["block"];
    let receipt = &row["receipt"];
    let mut cursor = Cursor::new(block, 1)?;
    let (recipient, deadline) = validate_lfj_v3_binding(&bound, number(&block["timestamp"])?)?;
    let tx = &bound.transaction;
    let nonce =
        authenticated_lfj_v3_call(tx, fees, text(&receipt["transactionHash"])?, signed)?.nonce;
    let swap = Swap {
        tx: tx.clone(),
        recipient,
        sell_x: bound.lfj_first,
        input: bound.max_input.clone(),
        output: bound.expected_output.clone(),
        deadline,
        intrinsic: intrinsic(&hex::decode(&tx.data[2..]).map_err(|_| bad())?),
    };
    let execution = cursor.execute(swap, nonce, fees, &row["transaction"], receipt)?;
    if execution.success {
        events(&bound, &execution.swap, receipt, &mut cursor.next_log)?;
    }
    cursor.finish()?;
    balances(&bound, &execution, row)?;
    let mut report = execution.report(binding, block, &hash(row)?, None);
    for (key, amount) in [
        ("intermediateDelivered", &bound.mid_delivered),
        ("intermediateSpent", &bound.mid_input),
        ("intermediateSurplus", &bound.intermediate_surplus),
    ] {
        report[key] = if execution.success {
            json!(amount)
        } else {
            json!("0")
        };
    }
    Ok(report)
}

fn events(bound: &BoundSwap, swap: &Swap, receipt: &Value, next: &mut u64) -> Result<()> {
    let logs = receipt["logs"].as_array().ok_or_else(bad)?;
    let first = Leg {
        pool: if bound.lfj_first { LFJ } else { UNI },
        executor: &swap.tx.to,
        recipient: &swap.tx.to,
        sell_x: true,
        input: &swap.input,
        output: &bound.mid_delivered,
    };
    let second = Leg {
        pool: if bound.lfj_first { UNI } else { LFJ },
        executor: &swap.tx.to,
        recipient: &swap.recipient,
        sell_x: false,
        input: &bound.mid_input,
        output: &swap.output,
    };
    // A V3 swap emits exactly one Swap. LFJ emits one per crossed bin.
    if bound.lfj_first {
        let (last, bins) = logs.split_last().ok_or_else(bad)?;
        swaps(receipt, bins, &first, next)?;
        v3_swap(receipt, last, &second, next)
    } else {
        let (head, bins) = logs.split_first().ok_or_else(bad)?;
        v3_swap(receipt, head, &first, next)?;
        swaps(receipt, bins, &second, next)
    }
}

fn v3_swap(receipt: &Value, log: &Value, leg: &Leg<'_>, next: &mut u64) -> Result<()> {
    check_log(
        receipt,
        log,
        leg,
        b"Swap(address,address,int256,int256,uint160,uint128,int24)",
        next,
    )?;
    let raw = data::<160>(&log["data"])?;
    let (paid, sent) = raw[..64].split_at(32);
    let (paid, sent) = if leg.sell_x {
        (paid, sent)
    } else {
        (sent, paid)
    };
    if paid != leg.input.to_be_bytes()?
        || U256::from_be_slice(sent).wrapping_neg()
            != U256::from_be_bytes(leg.output.to_be_bytes()?)
        || raw[96..112] != [0; 16]
    {
        return Err(bad());
    }
    let sqrt = Amount::from_be_bytes(&raw[64..96])?;
    let price_tick = v3::tick_at_sqrt_ratio(&sqrt.0)?;
    let tick = i32::from_be_bytes(raw[156..].try_into().map_err(|_| bad())?);
    // Moving left across an initialized boundary leaves the active tick
    // immediately below the tick corresponding to the exact sqrt price.
    if raw[128..156] != [if tick < 0 { 0xff } else { 0 }; 28]
        || (tick != price_tick
            && !(leg.sell_x
                && tick == price_tick - 1
                && sqrt.0 == v3::sqrt_ratio_at_tick(price_tick)?))
    {
        return Err(bad());
    }
    Ok(())
}

fn balances(bound: &BoundSwap, execution: &Execution, row: &Value) -> Result<()> {
    let before = |name: &str| decimal(&row["before"][name]);
    let after = |name: &str| decimal(&row["after"][name]);
    let native = before("native")?;
    evm_native_cost::validate_maximum_funding(&execution.cost, &native)?;
    if before("nonce")? != Amount(execution.nonce.into())
        || after("nonce")? != Amount(execution.nonce.checked_add(1).ok_or_else(bad)?.into())
        || native.0 != after("native")?.0 + &execution.cost.execution_fee.0
        || before("executorMid")? != after("executorMid")?
    {
        return Err(bad());
    }
    if execution.success {
        if before("allowance")? != bound.max_input || after("allowance")? != Amount::zero() {
            return Err(bad());
        }
        // The full first-hop delivery must fit before spending or refunding it.
        Amount::checked(before("executorMid")?.0 + &bound.mid_delivered.0)?;
    } else if before("allowance")? != after("allowance")? {
        return Err(bad());
    }
    let zero = Amount::zero();
    for (name, credit, amount) in [
        ("payerSell", false, &bound.max_input),
        ("firstSell", true, &bound.max_input),
        ("firstMid", false, &bound.mid_delivered),
        ("secondMid", true, &bound.mid_input),
        ("secondBuy", false, &bound.expected_output),
        ("recipientBuy", true, &bound.expected_output),
        ("payerMid", true, &bound.intermediate_surplus),
    ] {
        let change = if execution.success { amount } else { &zero };
        let (a, b) = (before(name)?, after(name)?);
        let (higher, lower) = if credit { (b, a) } else { (a, b) };
        if higher.0 != lower.0 + &change.0 {
            return Err(bad());
        }
    }
    Ok(())
}
