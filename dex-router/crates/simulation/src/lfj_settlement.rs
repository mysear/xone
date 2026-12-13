//! Accounting for one isolated WAVAX/USDC swap in the local LFJ replay.
//! The modeled tokens emit no events. The pair's per-bin Swap events,
//! signed transaction and before/after balances must all agree. The caller
//! supplies trusted binding and VM observations, not proofs of inclusion.
use crate::op_transaction::authenticated_lfj_call;
use revm::primitives::keccak256;
use serde_json::{json, Value};
use xone_domain::{
    err, hash, protocols::validate_address, singleton::ZERO_ADDRESS, Amount, Result,
};
use xone_execution_plan::Transaction;
use xone_execution_preparation::{evm_native_cost, evm_rpc::LfjFees};

const PAIR: &str = "0xd446eb1660f766d533beceef890df7a69d26f7d1";
const WAVAX: &str = "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";

fn bad() -> xone_domain::Error {
    err("LFJ_SETTLEMENT_MISMATCH")
}

fn text(v: &Value) -> Result<&str> {
    v.as_str().ok_or_else(bad)
}

fn decimal(v: &Value) -> Result<Amount> {
    text(v)?.parse()
}

fn digits(v: &Value) -> Result<&str> {
    let s = text(v)?.strip_prefix("0x").ok_or_else(bad)?;
    if s.is_empty()
        || !s
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(bad());
    }
    Ok(s)
}

fn data<const N: usize>(v: &Value) -> Result<[u8; N]> {
    let mut out = [0; N];
    hex::decode_to_slice(digits(v)?, &mut out).map_err(|_| bad())?;
    Ok(out)
}

fn quantity(v: &Value) -> Result<Amount> {
    let hex = digits(v)?;
    if hex.len() > 64 || (hex.len() > 1 && hex.starts_with('0')) {
        return Err(bad());
    }
    Amount::from_be_bytes(&hex::decode(format!("{hex:0>64}")).map_err(|_| bad())?)
}

fn number(v: &Value) -> Result<u64> {
    u64::try_from(quantity(v)?.0).map_err(|_| bad())
}

struct Swap {
    tx: Transaction,
    recipient: String,
    sell_x: bool,
    input: Amount,
    output: Amount,
    deadline: u64,
    intrinsic: u64,
}

fn decode(binding: &Value) -> Result<Swap> {
    let tx: Transaction =
        serde_json::from_value(binding["transaction"].clone()).map_err(|_| bad())?;
    let abi = data::<228>(&binding["transaction"]["data"])?;
    let selector = keccak256(b"execute(bool,bool,address,address,uint256,uint256,uint256)");
    if abi[..4] != selector[..4] {
        return Err(bad());
    }
    let word = |i: usize| &abi[4 + 32 * i..36 + 32 * i];
    let flag = |i| match word(i) {
        bytes if bytes[..31] == [0; 31] && bytes[31] <= 1 => Ok(bytes[31] == 1),
        _ => Err(bad()),
    };
    let exact = flag(0)?;
    let sell_x = flag(1)?;
    let recipient = format!("0x{}", hex::encode(&word(3)[12..]));
    for address in [&tx.from, &tx.to, &recipient] {
        validate_address(address)?;
        if [
            ZERO_ADDRESS,
            PAIR,
            WAVAX,
            USDC,
            "0xee5a90098b270596ec35d637b30d908c862c86df",
            "0x8e42f2f4101563bf679975178e880fd87d3efd4e",
        ]
        .contains(&address.as_str())
        {
            return Err(bad());
        }
    }
    let input = Amount::from_be_bytes(word(4))?;
    let minimum = Amount::from_be_bytes(word(5))?;
    let output = decimal(&binding["expected_output"])?;
    let deadline = u64::try_from(Amount::from_be_bytes(word(6))?.0).map_err(|_| bad())?;
    if tx.to == tx.from
        || tx.to == recipient
        || word(2)[..12] != [0; 12]
        || word(3)[..12] != [0; 12]
        || tx.from != format!("0x{}", hex::encode(&word(2)[12..]))
        || [&input, &minimum, &output]
            .iter()
            .any(|n| !(1..=128).contains(&n.0.bits()))
        || output < minimum
        || deadline == 0
    {
        return Err(bad());
    }
    let pool_hash = &binding["pool_state_hashes"][PAIR];
    let code = &binding["executor"]["code_sha256"];
    for digest in [pool_hash, code, &binding["plan_hash"]] {
        let digest = text(digest)?;
        if digest.len() != 64
            || !digest
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        {
            return Err(bad());
        }
    }
    let surplus = if exact {
        Amount(&output.0 - &minimum.0)
    } else {
        Amount::zero()
    };
    let mut expected = json!({
        "transaction": tx, "executor":{"target":tx.to,"code_sha256":code},
        "allowance":{"token":if sell_x { WAVAX } else { USDC },"owner":tx.from,"spender":tx.to,"amount":input},
        "pool_state_hashes":{(PAIR):pool_hash},"min_output":minimum,"max_input":input,
        "expected_output":output,"output_surplus":surplus,"exact_out":exact,
        "plan_hash":binding["plan_hash"],"binding_hash":""
    });
    expected["binding_hash"] = json!(hash(&("lfj-single/1", &expected))?);
    if &expected != binding {
        return Err(bad());
    }
    let intrinsic = 21_000
        + abi
            .iter()
            .map(|&b| if b == 0 { 4u64 } else { 16 })
            .sum::<u64>();
    Ok(Swap {
        tx,
        recipient,
        sell_x,
        input,
        output,
        deadline,
        intrinsic,
    })
}

// Match the v2.1 decoder in chain-parser-go. Each bin credits the input
// net of protocol fees, with X in the low half of each packed word.
fn swaps(receipt: &Value, swap: &Swap, success: bool) -> Result<()> {
    let logs = receipt["logs"].as_array().ok_or_else(bad)?;
    if !success {
        return if logs.is_empty() { Ok(()) } else { Err(bad()) };
    }
    let topic = keccak256(b"Swap(address,address,uint24,bytes32,bytes32,uint24,bytes32,bytes32)");
    let indexed = |s: &str| format!("0x{:0>64}", &s[2..]);
    let topics = json!([
        format!("{topic:#x}"),
        indexed(&swap.tx.to),
        indexed(&swap.recipient)
    ]);
    let (mut spent, mut received) = (0u128, 0u128);
    let mut previous = None;
    for (i, log) in logs.iter().enumerate() {
        if log["address"] != PAIR
            || log["topics"] != topics
            || log.get("removed").is_some_and(|v| v != false)
            || number(&log["logIndex"])? != i as u64
            || [
                "blockHash",
                "blockNumber",
                "transactionHash",
                "transactionIndex",
            ]
            .iter()
            .any(|k| log[*k] != receipt[*k])
        {
            return Err(bad());
        }
        let raw = data::<192>(&log["data"])?;
        let bin = u32::from_be_bytes(raw[28..32].try_into().map_err(|_| bad())?);
        if raw[..29] != [0; 29]
            || raw[96..125] != [0; 29]
            || previous.is_some_and(|last| {
                if swap.sell_x {
                    bin >= last
                } else {
                    bin <= last
                }
            })
        {
            return Err(bad());
        }
        previous = Some(bin);
        let amount = |index: usize, x: bool| -> Result<u128> {
            let offset = index * 32 + if x { 16 } else { 0 };
            Ok(u128::from_be_bytes(
                raw[offset..offset + 16].try_into().map_err(|_| bad())?,
            ))
        };
        for i in [1, 2, 4, 5] {
            if amount(i, if i == 2 { swap.sell_x } else { !swap.sell_x })? != 0 {
                return Err(bad());
            }
        }
        let protocol = amount(5, swap.sell_x)?;
        let fee = amount(4, swap.sell_x)?;
        let input = amount(1, swap.sell_x)?
            .checked_add(protocol)
            .ok_or_else(bad)?;
        if input == 0 || protocol > fee || fee > input {
            return Err(bad());
        }
        spent = spent.checked_add(input).ok_or_else(bad)?;
        received = received
            .checked_add(amount(2, !swap.sell_x)?)
            .ok_or_else(bad)?;
    }
    if Amount(spent.into()) != swap.input || Amount(received.into()) != swap.output {
        return Err(bad());
    }
    Ok(())
}

/// Reconcile one locally mined transaction. The block must contain exactly
/// that transaction, so unrelated changes cannot explain any balance delta.
pub fn reconcile(
    binding: &Value,
    fees: &LfjFees,
    signed: &str,
    observation: &Value,
) -> Result<Value> {
    check(binding, fees, signed, observation).map_err(|_| bad())
}

fn check(binding: &Value, fees: &LfjFees, signed: &str, observation: &Value) -> Result<Value> {
    let swap = decode(binding)?;
    let block = &observation["block"];
    let transaction = &observation["transaction"];
    let receipt = &observation["receipt"];
    let tx_hash = text(&receipt["transactionHash"])?;
    let nonce = authenticated_lfj_call(&swap.tx, fees, tx_hash, signed)?.nonce;
    let success = match text(&receipt["status"])? {
        "0x1" => true,
        "0x0" => false,
        _ => return Err(bad()),
    };
    let gas = number(&receipt["gasUsed"])?;
    let base_fee = quantity(&block["baseFeePerGas"])?;
    let cost = evm_native_cost::measured_native_cost(
        gas,
        fees.gas_limit,
        &base_fee,
        &fees.max_fee_per_gas,
        Some(&fees.max_priority_fee_per_gas),
    )?;
    if data::<32>(&block["hash"])? == [0; 32]
        || number(&block["number"])? == 0
        || number(&block["timestamp"])? > swap.deadline
        || block["transactions"] != json!([tx_hash])
        || number(&block["gasUsed"])? != gas
        || number(&block["gasLimit"])? < fees.gas_limit
        || gas < swap.intrinsic
        || !matches!(receipt.get("contractAddress"), Some(Value::Null))
        || number(&receipt["cumulativeGasUsed"])? != gas
        || quantity(&receipt["effectiveGasPrice"])? != cost.effective_gas_price
    {
        return Err(bad());
    }
    for v in [transaction, receipt] {
        if v["blockHash"] != block["hash"]
            || v["blockNumber"] != block["number"]
            || v["transactionIndex"] != "0x0"
            || v["type"] != "0x2"
            || v["from"] != swap.tx.from
            || v["to"] != swap.tx.to
        {
            return Err(bad());
        }
    }
    if transaction["hash"] != tx_hash
        || number(&transaction["chainId"])? != 43114
        || number(&transaction["nonce"])? != nonce
        || transaction["value"] != "0x0"
        || transaction["input"] != swap.tx.data
        || transaction["accessList"] != json!([])
        || number(&transaction["gas"])? != fees.gas_limit
        || quantity(&transaction["gasPrice"])? != cost.effective_gas_price
        || quantity(&transaction["maxFeePerGas"])? != fees.max_fee_per_gas
        || quantity(&transaction["maxPriorityFeePerGas"])? != fees.max_priority_fee_per_gas
    {
        return Err(bad());
    }
    swaps(receipt, &swap, success)?;
    let before = &observation["before"];
    let after = &observation["after"];
    let native = decimal(&before["native"])?;
    evm_native_cost::validate_maximum_funding(&cost, &native)?;
    if before["nonce"] != nonce.to_string()
        || after["nonce"] != nonce.checked_add(1).ok_or_else(bad)?.to_string()
        || decimal(&after["native"])?.0 + &cost.execution_fee.0 != native.0
    {
        return Err(bad());
    }
    let (spent, received) = if success {
        if decimal(&before["allowance"])? != swap.input {
            return Err(bad());
        }
        (swap.input, swap.output)
    } else {
        (Amount::zero(), Amount::zero())
    };
    for (key, delta, increase) in [
        ("payerSell", &spent, false),
        ("allowance", &spent, false),
        ("poolSell", &spent, true),
        ("poolBuy", &received, false),
        ("recipientBuy", &received, true),
    ] {
        let (low, high) = if increase {
            (before, after)
        } else {
            (after, before)
        };
        if decimal(&low[key])?.0 + &delta.0 != decimal(&high[key])?.0 {
            return Err(bad());
        }
    }
    Ok(json!({
        "scope":"LOCAL_SINGLE_TRANSACTION_BLOCK", "finalized":false,
        "bindingHash":binding["binding_hash"],"transactionHash":tx_hash,
        "blockHash":block["hash"],"observationHash":hash(observation)?,
        "status": if success {"SUCCEEDED"} else {"REVERTED"},
        "spent":spent,"received":received,"gasUsed":gas.to_string(),
        "nativeFee":cost.execution_fee,"effectiveGasPrice":cost.effective_gas_price
    }))
}
