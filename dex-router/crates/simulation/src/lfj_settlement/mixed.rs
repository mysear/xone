use super::{
    bad, check_log, data, intrinsic, number, swaps, text, Amount, Cursor, Execution, Leg, Order,
    Result, Swap, Value,
};
use crate::op_transaction::authenticated_lfj_v3_call;
use revm::primitives::U256;
use xone_domain::v3;
use xone_execution_plan::lfj_v3::BoundSwap;
use xone_execution_preparation::evm_rpc::validate_lfj_v3_binding;

pub(super) const LFJ: &str = "0x2d8c887a9b691f2b185d76cb3f7408163bc6717d";
pub(super) const UNI: &str = "0x804226ca4edb38e7ef56d16d16e92dc3223347a0";

pub(super) struct Intermediate {
    pub(super) delivered: Amount,
    pub(super) spent: Amount,
    pub(super) surplus: Amount,
}

pub(super) fn execute(
    order: &Order<'_>,
    row: &Value,
    cursor: &mut Cursor<'_>,
    traded: bool,
) -> Result<Execution> {
    let bound: BoundSwap = serde_json::from_value(order.binding.clone()).map_err(|_| bad())?;
    let block = cursor.block;
    let receipt = &row["receipt"];
    let (swap, exact_in) = decode(&bound, number(&block["timestamp"])?)?;
    let tx = &bound.transaction;
    let nonce = authenticated_lfj_v3_call(
        tx,
        order.fees,
        text(&receipt["transactionHash"])?,
        order.signed,
    )?
    .nonce;
    let mut execution = cursor.execute(swap, nonce, order.fees, &row["transaction"], receipt)?;
    execution.intermediate = Some(if execution.success {
        events(
            &bound,
            &mut execution.swap,
            receipt,
            &mut cursor.next_log,
            traded && exact_in,
        )?
    } else {
        Intermediate {
            delivered: Amount::zero(),
            spent: Amount::zero(),
            surplus: Amount::zero(),
        }
    });
    Ok(execution)
}

pub(super) fn decode(bound: &BoundSwap, timestamp: u64) -> Result<(Swap, bool)> {
    let (recipient, deadline) = validate_lfj_v3_binding(bound, timestamp)?;
    // validate_lfj_v3_binding verified the selector and exact ABI length.
    let abi = hex::decode(&bound.transaction.data[2..]).map_err(|_| bad())?;
    let swap = Swap {
        tx: bound.transaction.clone(),
        recipient,
        sell_x: bound.lfj_first,
        input: bound.max_input.clone(),
        output: bound.expected_output.clone(),
        deadline,
        intrinsic: intrinsic(&abi),
    };
    Ok((swap, abi.len() == 4 + 6 * 32))
}

fn events(
    bound: &BoundSwap,
    swap: &mut Swap,
    receipt: &Value,
    next: &mut u64,
    reprice: bool,
) -> Result<Intermediate> {
    let logs = receipt["logs"].as_array().ok_or_else(bad)?;
    let first = Leg {
        pool: if bound.lfj_first { LFJ } else { UNI },
        executor: &swap.tx.to,
        recipient: &swap.tx.to,
        sell_x: true,
    };
    let second = Leg {
        pool: if bound.lfj_first { UNI } else { LFJ },
        executor: &swap.tx.to,
        recipient: &swap.recipient,
        sell_x: false,
    };
    // A V3 swap emits exactly one Swap. LFJ emits one per crossed bin.
    let ((paid, delivered), (spent, received)) = if bound.lfj_first {
        let (last, bins) = logs.split_last().ok_or_else(bad)?;
        (
            swaps(receipt, bins, &first, next)?,
            v3_swap(receipt, last, &second, next)?,
        )
    } else {
        let (head, bins) = logs.split_first().ok_or_else(bad)?;
        (
            v3_swap(receipt, head, &first, next)?,
            swaps(receipt, bins, &second, next)?,
        )
    };
    settle(bound, swap, reprice, (paid, delivered), (spent, received))
}

pub(super) fn settle(
    bound: &BoundSwap,
    swap: &mut Swap,
    reprice: bool,
    (paid, delivered): (Amount, Amount),
    (spent, received): (Amount, Amount),
) -> Result<Intermediate> {
    // Only ExactIn can diverge from the fixed snapshot.
    // In that case all USDC from the first leg must fund the second leg.
    if paid != swap.input
        || received < bound.min_output
        || (reprice && delivered != spent)
        || (!reprice
            && (delivered != bound.mid_delivered
                || spent != bound.mid_input
                || received != bound.expected_output))
    {
        return Err(bad());
    }
    swap.output = received;
    Ok(Intermediate {
        delivered,
        spent,
        surplus: bound.intermediate_surplus.clone(),
    })
}

pub(super) fn v3_swap(
    receipt: &Value,
    log: &Value,
    leg: &Leg<'_>,
    next: &mut u64,
) -> Result<(Amount, Amount)> {
    check_log(
        receipt,
        log,
        leg,
        b"Swap(address,address,int256,int256,uint160,uint128,int24)",
        next,
    )?;
    let (paid, sent) = v3_swap_deltas(&data::<160>(&log["data"])?, leg.sell_x)?;
    if paid.0.bits() > 128 || sent.0.bits() > 128 {
        return Err(bad());
    }
    Ok((paid, sent))
}

/// Decode the two signed pool deltas in a V3 Swap event as positive
/// (input, output) amounts and check its ABI fields and price/tick pair.
/// The caller verifies indexed topics and any route-specific amount limits.
pub fn v3_swap_deltas(raw: &[u8; 160], sell_token0: bool) -> Result<(Amount, Amount)> {
    let (paid, sent) = raw[..64].split_at(32);
    let (paid, sent) = if sell_token0 {
        (paid, sent)
    } else {
        (sent, paid)
    };
    let paid = Amount::from_be_bytes(paid)?;
    let sent =
        Amount::from_be_bytes(&U256::from_be_slice(sent).wrapping_neg().to_be_bytes::<32>())?;
    if !(1..=255).contains(&paid.0.bits())
        || !(1..=255).contains(&sent.0.bits())
        || raw[96..112] != [0; 16]
    {
        return Err(bad());
    }
    let sqrt = Amount::from_be_bytes(&raw[64..96])?;
    let price_tick = v3::tick_at_sqrt_ratio(&sqrt.0)?;
    let tick = i32::from_be_bytes(raw[156..].try_into().map_err(|_| bad())?);
    // Both executors set the lower price limit one unit above MIN_SQRT_RATIO.
    if !(v3::MIN_TICK..v3::MAX_TICK).contains(&tick)
        || (price_tick == v3::MIN_TICK && sqrt.0 == v3::sqrt_ratio_at_tick(v3::MIN_TICK)?)
    {
        return Err(bad());
    }
    // Moving left across an initialized boundary leaves the active tick
    // immediately below the tick corresponding to the exact sqrt price.
    if raw[128..156] != [if tick < 0 { 0xff } else { 0 }; 28]
        || (tick != price_tick
            && !(sell_token0
                && tick == price_tick - 1
                && sqrt.0 == v3::sqrt_ratio_at_tick(price_tick)?))
    {
        return Err(bad());
    }
    Ok((paid, sent))
}

#[test]
fn v3_swap_respects_executor_price_floor_and_leftward_tick_boundary() {
    let valid = |price: u64, tick: i32| {
        let mut raw = [0; 160];
        raw[31] = 1;
        raw[32..64].fill(0xff);
        raw[88..96].copy_from_slice(&price.to_be_bytes());
        raw[127] = 1;
        raw[128..156].fill(0xff);
        raw[156..].copy_from_slice(&tick.to_be_bytes());
        v3_swap_deltas(&raw, true).is_ok()
    };
    let min = 4_295_128_739;
    assert!(!valid(min, v3::MIN_TICK - 1));
    assert!(!valid(min, v3::MIN_TICK));
    assert!(!valid(min + 1, v3::MIN_TICK - 1));
    assert!(valid(min + 1, v3::MIN_TICK));
    let next = u64::try_from(v3::sqrt_ratio_at_tick(v3::MIN_TICK + 1).unwrap()).unwrap();
    assert!(valid(next, v3::MIN_TICK));
    assert!(!valid(next + 1, v3::MIN_TICK));
}
