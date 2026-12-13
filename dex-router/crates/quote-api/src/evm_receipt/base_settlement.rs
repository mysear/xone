//! Accounting for an observed block. Inclusion is checked by the caller and
//! does not establish finality, fork activation or token balance proofs.
use super::{
    balance, err, json, keccak256, quantity, quantity_u64, receipt_bytes, settlement_balances,
    Amount, Api, BalancePoint, Context, Result, Value, ZERO_ADDRESS,
};
use futures_util::future::try_join_all;
use std::collections::{BTreeMap, BTreeSet};
use xone_execution_preparation::{
    evm::intrinsic_gas_lower_bound, evm_native_cost, evm_rpc::base_split_deposit_parameters,
    op_chain_cost as cost, op_packed_cost as packed,
};
use xone_simulation::{
    lfj_settlement::v3_swap_deltas,
    op_transaction::{authenticate_user, AuthenticatedUser},
};

mod pool_audit;
mod token_proof;
pub(crate) use token_proof::validate_token_proof;

const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const MAX_BYTES: usize = 512;

fn bad() -> xone_domain::Error {
    err("EVM_NODE_RECEIPT_MISMATCH")
}

fn address(word: &[u8]) -> Result<String> {
    if word[..12] != [0; 12] || word[12..] == [0; 20] {
        return Err(bad());
    }
    Ok(format!("0x{}", hex::encode(&word[12..])))
}

fn positive_delta(word: &[u8]) -> Result<Amount> {
    let amount = Amount::from_be_bytes(word)?;
    if !(1..=255).contains(&amount.0.bits()) {
        return Err(bad());
    }
    Ok(amount)
}

struct Swap {
    domain: &'static str,
    caller: String,
    executor: String,
    recipient: String,
    sell: &'static str,
    buy: &'static str,
    pools: Vec<&'static str>,
    specified: Vec<Amount>,
    exact_out: bool,
    cap: Amount,
    minimum: Amount,
    deadline: u64,
}

pub(crate) fn validate_binding(binding: &Value) -> Result<&'static str> {
    let swap = bound_swap(binding)?;
    let mut unsigned = binding.clone();
    unsigned["binding_hash"] = "".into();
    if binding["binding_hash"] != xone_domain::hash(&(swap.domain, unsigned))? {
        return Err(bad());
    }
    Ok(swap.domain)
}

// Reconstruct the limits and ordered legs from the same ABI decoder used
// for settlement. The other side of the trade is an estimate, not a limit.
pub(crate) fn review_split(
    binding: &Value,
    spent: &Amount,
    received: &Amount,
    review: &mut Value,
) -> Result<()> {
    let swap = bound_swap(binding)?;
    if spent > &swap.cap
        || received < &swap.minimum
        || (swap.exact_out && received != &swap.minimum)
        || (!swap.exact_out && spent != &swap.cap)
    {
        return Err(bad());
    }
    review["recipient"] = swap.recipient.into();
    review["sellToken"] = swap.sell.into();
    review["buyToken"] = swap.buy.into();
    review["legs"] = json!(swap
        .pools
        .into_iter()
        .zip(swap.specified)
        .map(|(pool, amount)| json!({"pool":pool,"amount":amount}))
        .collect::<Vec<_>>());
    Ok(())
}

fn bound_swap(binding: &Value) -> Result<Swap> {
    let tx = &binding["transaction"];
    let data = super::receipt_hex(&tx["data"])?;
    if data.len() != 2 * (4 + 9 * 32) && data.len() != 2 * (4 + 7 * 32) {
        return Err(bad());
    }
    let data = hex::decode(data).map_err(|_| bad())?;
    let target = receipt_bytes::<20>(&tx["to"])?;
    decode(&data, &format!("0x{}", hex::encode(target)), binding)
}

// Decode the signed payload independently. A self-consistent binding hash
// alone cannot authorize different allowance, direction or limit fields.
fn decode(data: &[u8], target: &str, binding: &Value) -> Result<Swap> {
    if data.len() != 4 + 9 * 32 && data.len() != 4 + 7 * 32 {
        return Err(bad());
    }
    let encoded = format!("0x{}", hex::encode(data));
    let domain = xone_execution_plan::base_v3_split::binding_domain(&encoded).map_err(|_| bad())?;
    let word = |i: usize| &data[4 + i * 32..4 + (i + 1) * 32];
    let flag = |i| {
        let bytes = word(i);
        if bytes[..31] != [0; 31] || bytes[31] > 1 {
            return Err(bad());
        }
        Ok(bytes[31] == 1)
    };
    let exact_out = flag(0)?;
    let (sell, buy) = if flag(1)? { (WETH, USDC) } else { (USDC, WETH) };
    let (pools, payer_index, specified, limit_index) = match domain {
        "base-slipstream/1" => (vec![SLIP], 2, vec![positive_delta(word(4))?], 5),
        "base-v3-split/1" => (
            if flag(2)? {
                vec![SLIP, UNI]
            } else {
                vec![UNI, SLIP]
            },
            3,
            vec![positive_delta(word(5))?, positive_delta(word(6))?],
            7,
        ),
        _ => return Err(bad()),
    };
    let caller = address(word(payer_index))?;
    let recipient = address(word(payer_index + 1))?;
    let total = specified
        .iter()
        .try_fold(Amount::zero(), |sum, n| Amount::checked(sum.0 + &n.0))?;
    let limit = Amount::from_be_bytes(word(limit_index))?;
    if limit == Amount::zero() {
        return Err(bad());
    }
    let (cap, minimum) = if exact_out {
        (limit, total)
    } else {
        (total, limit)
    };
    let deadline =
        u64::try_from(Amount::from_be_bytes(word(limit_index + 1))?.0).map_err(|_| bad())?;
    let hashes = &binding["pool_state_hashes"];
    let digest = |v: &Value| {
        v.as_str().is_some_and(|s| {
            s.len() == 64
                && s.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        })
    };
    if [caller.as_str(), recipient.as_str(), target]
        .iter()
        .any(|a| {
            matches!(
                *a,
                UNI | SLIP | WETH | USDC | xone_domain::singleton::ZERO_ADDRESS
            )
        })
        || caller == target
        || recipient == target
        || binding.as_object().ok_or_else(bad)?.len() != 9
        || binding["transaction"]
            != json!({"chain_key":"evm:8453","from":caller,
            "to":target,"value":"0","data": encoded})
        || binding["executor"].as_object().ok_or_else(bad)?.len() != 2
        || binding["executor"]["target"] != target
        || !digest(&binding["plan_hash"])
        || hashes.as_object().ok_or_else(bad)?.len() != pools.len()
        || pools.iter().any(|pool| !digest(&hashes[*pool]))
        || binding["allowance"]
            != json!({"token":sell,"owner":caller,"spender":target,"amount":cap})
        || binding["exact_out"] != exact_out
        || binding["max_input"] != cap.to_string()
        || binding["min_output"] != minimum.to_string()
    {
        return Err(bad());
    }
    Ok(Swap {
        domain,
        caller,
        executor: target.to_owned(),
        recipient,
        sell,
        buy,
        pools,
        specified,
        exact_out,
        cap,
        minimum,
        deadline,
    })
}

fn indexed(log: &Value, emitter: &str, from: &str, to: &str) -> Result<()> {
    let topics = log["topics"].as_array().ok_or_else(bad)?;
    if log["address"] != emitter
        || topics.len() != 3
        || address(&receipt_bytes::<32>(&topics[1])?)? != from
        || address(&receipt_bytes::<32>(&topics[2])?)? != to
    {
        return Err(bad());
    }
    Ok(())
}

#[derive(serde::Serialize)]
struct Leg {
    pool: &'static str,
    spent: Amount,
    received: Amount,
}

fn settlement(
    swap: &Swap,
    receipt: &Value,
    timestamp: u64,
) -> Result<(Value, Amount, Amount, Vec<Leg>)> {
    let logs = receipt["logs"].as_array().ok_or_else(bad)?;
    let mut spent = Amount::zero();
    let mut received = Amount::zero();
    let mut legs = Vec::new();
    let status = match receipt["status"].as_str() {
        Some("0x0") if logs.is_empty() => "REVERTED",
        Some("0x1") if timestamp <= swap.deadline => {
            let transfer = keccak256(b"Transfer(address,address,uint256)");
            let trade = keccak256(b"Swap(address,address,int256,int256,uint160,uint128,int24)");
            // The pool transfers output, collects input in the executor's
            // callback, then emits Swap. Ignore unrelated events such as Approval.
            let mut events = logs.iter().filter_map(|log| {
                let topic = receipt_bytes::<32>(&log["topics"][0]).ok()?;
                (topic == transfer || topic == trade).then_some((topic, log))
            });
            let mut next = |topic, emitter: &str, from: &str, to: &str| {
                let (actual, log) = events.next().ok_or_else(bad)?;
                if actual != topic {
                    return Err(bad());
                }
                indexed(log, emitter, from, to)?;
                Ok(&log["data"])
            };
            for (&pool, specified) in swap.pools.iter().zip(&swap.specified) {
                let out = next(transfer, swap.buy, pool, &swap.recipient)?;
                let paid = next(transfer, swap.sell, &swap.caller, pool)?;
                let data = next(trade, pool, &swap.executor, &swap.recipient)?;
                let (input, output) =
                    v3_swap_deltas(&receipt_bytes::<160>(data)?, swap.sell == WETH)
                        .map_err(|_| bad())?;
                if positive_delta(&receipt_bytes::<32>(out)?)? != output
                    || positive_delta(&receipt_bytes::<32>(paid)?)? != input
                    || (if swap.exact_out { &output } else { &input }) != specified
                {
                    return Err(bad());
                }
                spent = Amount::checked(&spent.0 + &input.0)?;
                received = Amount::checked(&received.0 + &output.0)?;
                legs.push(Leg {
                    pool,
                    spent: input,
                    received: output,
                });
            }
            if events.next().is_some() || spent > swap.cap || received < swap.minimum {
                return Err(bad());
            }
            "SUCCESS"
        }
        _ => return Err(bad()),
    };
    let result = json!({"status":status,"spent":spent,"received":received,
        "unspentLimit":Amount(&swap.cap.0 - &spent.0),"recipient":swap.recipient,
        "sellToken":swap.sell,"buyToken":swap.buy,"legs":legs});
    Ok((result, spent, received, legs))
}

fn check_fees(
    receipt: &Value,
    fees: &Value,
    parameters: &packed::PackedParameters,
    wire: &[u8],
) -> Result<()> {
    let attrs = serde_json::to_value(parameters).map_err(|_| bad())?;
    if quantity(&receipt["effectiveGasPrice"])?.to_string() != fees["effective_gas_price"]
        || quantity(&receipt["l1Fee"])?.to_string() != fees["l1_data_fee"]
    {
        return Err(bad());
    }
    for (field, expected) in [
        ("operatorFee", &fees["operator_fee"]),
        ("operatorFeeScalar", &attrs["operator_fee_scalar"]),
        ("operatorFeeConstant", &attrs["operator_fee_constant"]),
        ("l1GasPrice", &attrs["l1_base_fee"]),
        ("l1BlobBaseFee", &attrs["l1_blob_base_fee"]),
        ("l1BaseFeeScalar", &attrs["base_fee_scalar"]),
        ("l1BlobBaseFeeScalar", &attrs["blob_base_fee_scalar"]),
    ] {
        if let Some(value) = receipt.get(field) {
            let actual = quantity(value)?;
            if expected != &actual.to_string()
                && !expected
                    .as_u64()
                    .is_some_and(|n| actual == Amount(n.into()))
            {
                return Err(bad());
            }
        }
    }
    if let Some(value) = receipt.get("l1GasUsed") {
        let data = packed::data_cost(parameters, packed::DataFeeRule::Fjord, wire, MAX_BYTES)?;
        if quantity_u64(value)? != data.l1_gas_used {
            return Err(bad());
        }
    }
    Ok(())
}

/// The caller has committed both ordered lists and capped the combined
/// signed body at 8 MiB. Only the target split has a 512-byte envelope cap.
pub(super) fn verify_da(
    block: &Value,
    receipts: &Value,
    wires: &[Vec<u8>],
) -> Result<packed::PackedParameters> {
    let receipts = receipts.as_array().ok_or_else(bad)?;
    let claimed = quantity_u64(&block["blobGasUsed"])?;
    if receipts.len() != wires.len() || claimed > quantity_u64(&block["gasLimit"])? {
        return Err(bad());
    }
    let parameters = base_split_deposit_parameters(
        wires.first().ok_or_else(bad)?,
        quantity_u64(&block["timestamp"])?,
    )
    .map_err(|_| bad())?;
    let mut total = 0u64;
    let mut seen_user = false;
    for (receipt, wire) in receipts.iter().zip(wires) {
        let kind = match *wire.first().ok_or_else(bad)? {
            0xc0..=0xff => 0,
            b @ (1 | 2 | 4 | 0x7e) => b,
            _ => return Err(bad()),
        };
        if quantity_u64(&receipt["type"])? != u64::from(kind) {
            return Err(bad());
        }
        if kind == 0x7e {
            if seen_user
                || receipt.get("daFootprintGasScalar").is_some()
                || receipt.get("blobGasUsed").is_some()
            {
                return Err(bad());
            }
            continue;
        }
        seen_user = true;
        let (scalar, gas) = parameters.jovian_da_footprint(wire).map_err(|_| bad())?;
        for (name, expected) in [("daFootprintGasScalar", scalar), ("blobGasUsed", gas)] {
            if let Some(value) = receipt.get(name) {
                if quantity_u64(value)? != expected {
                    return Err(bad());
                }
            }
        }
        total = total.checked_add(gas).ok_or_else(bad)?;
    }
    if total != claimed {
        return Err(bad());
    }
    Ok(parameters)
}

pub(super) struct Settlement {
    pub(super) value: Value,
    swap: Swap,
    legs: Vec<Leg>,
    spent: Amount,
    received: Amount,
    fees: cost::ChainCost,
    payer: cost::Address,
    nonce: u64,
}

impl Settlement {
    pub(super) async fn check_balances(
        &mut self,
        api: &Api,
        block: &Value,
        index: usize,
        count: usize,
        check_pool_balances: bool,
    ) -> Result<()> {
        let hash = block["hash"].as_str().ok_or_else(bad)?;
        let next = self.nonce.checked_add(1).ok_or_else(bad)?;
        let before = BalancePoint::Transaction(hash, index);
        // The block's final balances are usable only for the last transaction.
        // Jovian blocks have no withdrawals to apply after execution.
        let after = if index + 1 == count {
            BalancePoint::Block(hash, None)
        } else {
            BalancePoint::Transaction(hash, index + 1)
        };
        let context = Context {
            chain_key: "evm:8453".into(),
            caller: self.swap.caller.clone(),
            recipient: self.swap.recipient.clone(),
            sell_token: self.swap.sell.into(),
            buy_token: self.swap.buy.into(),
            // Balance RPCs consume only the identities, not quote policy.
            slippage_bps: 0,
            deadline_ms: 0,
        };
        let beneficiary = receipt_bytes::<20>(&block["miner"])?;
        // Fee roles may share an account. Read the payer once through the
        // nonce-checked path and every other distinct native balance once.
        let mut recipients = BTreeSet::from([
            beneficiary,
            cost::BASE_FEE_VAULT,
            cost::L1_FEE_VAULT,
            cost::OPERATOR_FEE_VAULT,
        ]);
        recipients.remove(&self.payer);
        let context = &context;
        let recipient_reads = recipients.into_iter().map(|address| async move {
            let owner = format!("0x{}", hex::encode(address));
            let (initial, final_balance) = tokio::try_join!(
                balance(api, context, ZERO_ADDRESS, &owner, before),
                balance(api, context, ZERO_ADDRESS, &owner, after),
            )?;
            Ok::<_, xone_domain::Error>((address, initial, final_balance))
        });
        let (
            (payer_before, sell_before, buy_before),
            (payer_after, sell_after, buy_after),
            credits,
        ) = tokio::try_join!(
            settlement_balances(api, context, before, self.nonce),
            settlement_balances(api, context, after, next),
            try_join_all(recipient_reads),
        )?;
        if sell_before.0 != &sell_after.0 + &self.spent.0
            || buy_after.0 != &buy_before.0 + &self.received.0
        {
            return Err(bad());
        }
        let mut initial = BTreeMap::from([(self.payer, payer_before.clone())]);
        let mut final_balances = BTreeMap::from([(self.payer, payer_after.clone())]);
        for (address, start, end) in credits {
            initial.insert(address, start);
            final_balances.insert(address, end);
        }
        let payer_cost = self
            .fees
            .audit_fee_only_balances(self.payer, beneficiary, &initial, &final_balances)
            .map_err(|_| bad())?;
        let mut accounts = serde_json::Map::new();
        for (address, amount) in initial {
            accounts.insert(
                format!("0x{}", hex::encode(address)),
                json!({"before":amount, "after":final_balances[&address]}),
            );
        }
        self.value["balances"] = json!({
            "payerCost":payer_cost, "nativeAccounts":accounts, "beneficiary":block["miner"],
            "payerNativeBefore":payer_before, "payerNativeAfter":payer_after,
            "callerSellBefore":sell_before, "callerSellAfter":sell_after,
            "recipientBuyBefore":buy_before, "recipientBuyAfter":buy_after,
            "nonceBefore":self.nonce, "nonceAfter":next,
        });
        if check_pool_balances {
            let audit = self.pool_audit(api, context, before, after).await?;
            self.value["balances"]["poolAudit"] = audit;
        }
        Ok(())
    }
}

fn signed_swap(
    hash: &Value,
    wire: &[u8],
    binding: &Value,
) -> Result<(AuthenticatedUser, Swap, cost::Address)> {
    let payer = receipt_bytes::<20>(&binding["transaction"]["from"])?;
    let user = authenticate_user(
        8453,
        receipt_bytes::<32>(hash)?.into(),
        payer.into(),
        wire,
        MAX_BYTES,
    )
    .map_err(|_| bad())?;
    let env = user.environment();
    if user.transaction_type() != 2 || !env.access_list.is_empty() || !env.value.is_zero() {
        return Err(bad());
    }
    let target = format!("{:#x}", env.transact_to.to().ok_or_else(bad)?);
    let swap = decode(&env.data, &target, binding)?;
    Ok((user, swap, payer))
}

fn check_intrinsic_gas(binding: &Value, gas: u64) -> Result<()> {
    let data = binding["transaction"]["data"].as_str().ok_or_else(bad)?;
    if gas < intrinsic_gas_lower_bound(data)? {
        return Err(bad());
    }
    Ok(())
}

// Only signed limits are available before inclusion. Jovian L1 and operator
// charges require the block's deposit parameters and the execution receipt.
pub(super) fn reconcile_pending(hash: &str, wire: &str, binding: &Value) -> Result<Value> {
    let body = wire
        .strip_prefix("0x")
        .filter(|s| s.len() <= MAX_BYTES * 2 && !s.bytes().any(|b| b.is_ascii_uppercase()))
        .ok_or_else(bad)?;
    let wire = hex::decode(body).map_err(|_| bad())?;
    let (user, _, _) = signed_swap(&json!(hash), &wire, binding)?;
    let env = user.environment();
    check_intrinsic_gas(binding, env.gas_limit)?;
    let cap = Amount::from_be_bytes(&env.gas_price.to_be_bytes::<32>())?;
    evm_native_cost::reserve(env.gas_limit, &cap)?;
    let tip = env.gas_priority_fee.ok_or_else(bad)?;
    Ok(json!({
        "nonce":env.nonce.ok_or_else(bad)?.to_string(), "gasLimit":env.gas_limit.to_string(),
        "maxFeePerGas":cap, "maxPriorityFeePerGas":Amount::from_be_bytes(&tip.to_be_bytes::<32>())?
    }))
}

pub(super) fn reconcile(
    block: &Value,
    receipt: &Value,
    parameters: &packed::PackedParameters,
    wire: &[u8],
    binding: &Value,
) -> Result<Settlement> {
    let (user, swap, payer) = signed_swap(&receipt["transactionHash"], wire, binding)?;
    let env = user.environment();
    let timestamp = quantity_u64(&block["timestamp"])?;
    let (mut result, spent, received, legs) = settlement(&swap, receipt, timestamp)?;
    let gas_used = quantity_u64(&receipt["gasUsed"])?;
    check_intrinsic_gas(binding, gas_used)?;
    let tip = env.gas_priority_fee.ok_or_else(bad)?;
    let fees = cost::fee_only_cost(
        &cost::ExecutionInputs {
            gas_used,
            gas_limit: env.gas_limit,
            base_fee: &quantity(&block["baseFeePerGas"])?,
            maximum_gas_price: &Amount::from_be_bytes(&env.gas_price.to_be_bytes::<32>())?,
            priority_gas_price: Some(&Amount::from_be_bytes(&tip.to_be_bytes::<32>())?),
            value: &Amount::zero(),
        },
        cost::RollupInputs::Packed {
            parameters,
            rules: cost::PackedRules::Jovian,
        },
        wire,
        MAX_BYTES,
    )
    .map_err(|_| bad())?;
    result["fees"] = serde_json::to_value(&fees).map_err(|_| bad())?;
    check_fees(receipt, &result["fees"], parameters, wire)?;
    result["gasUsed"] = gas_used.into();
    result["feeModel"] = "JOVIAN".into();
    Ok(Settlement {
        value: result,
        swap,
        legs,
        spent,
        received,
        fees,
        payer,
        nonce: env.nonce.ok_or_else(bad)?,
    })
}

#[test]
fn signed_limit_and_mined_usage_must_cover_the_calldata() {
    let binding = json!({"transaction":{"data":"0x00ff"}});
    assert!(check_intrinsic_gas(&binding, 21_019).is_err());
    check_intrinsic_gas(&binding, 21_020).unwrap();
}

#[test]
fn pool_swap_rejects_wrong_direction_and_noncanonical_abi() {
    let mut words = [0u8; 160];
    words[31] = 5;
    words[32..64].fill(0xff); // -1
    words[83] = 1; // sqrtPriceX96 = 2^96
    words[127] = 1;
    let (paid, sent) = v3_swap_deltas(&words, true).unwrap();
    assert_eq!(
        (paid.to_string(), sent.to_string()),
        ("5".into(), "1".into())
    );
    assert!(v3_swap_deltas(&words, false).is_err());
    for (index, byte) in [
        (0, 0x80),   // negative input
        (31, 0),     // zero input
        (32, 0x7f),  // positive output
        (64, 1),     // uint160 price overflow
        (111, 1),    // uint128 liquidity overflow
        (128, 0xff), // incorrect sign extension
        (159, 1),    // price and tick disagree
    ] {
        let mut changed = words;
        changed[index] = byte;
        assert!(v3_swap_deltas(&changed, true).is_err(), "index {index}");
    }
    // Leftward crossing can report -1 at the exact tick zero boundary.
    words[128..].fill(0xff);
    v3_swap_deltas(&words, true).unwrap();
    words[95] = 1;
    assert!(v3_swap_deltas(&words, true).is_err());
}
