//! Accounting for LFJ swaps and two-hop LFJ/V3 routes. Local replays use
//! modeled tokens and before/after balances. External receipts require the
//! actual ERC20 events and an independently checked block commitment.
use crate::op_transaction::authenticated_lfj_call;
use revm::primitives::keccak256;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use xone_domain::{
    err, hash, protocols::validate_address, singleton::ZERO_ADDRESS, Amount, Result,
};
use xone_execution_plan::Transaction;
use xone_execution_preparation::{evm_native_cost, evm_rpc::LfjFees};

mod ledger;
mod mixed;
mod receipt;
pub use mixed::v3_swap_deltas;
pub use receipt::{
    receipt_accounts, reconcile_approval, reconcile_pending, reconcile_receipt,
    validate_receipt_binding, ReceiptAccounts,
};

/// Maximum number of complete signed swap observations accepted per local replay.
pub const MAX_BLOCK_ORDERS: usize = 256;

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
    Ok(Swap {
        tx,
        recipient,
        sell_x,
        input,
        output,
        deadline,
        intrinsic: intrinsic(&abi),
    })
}

fn intrinsic(abi: &[u8]) -> u64 {
    21_000
        + abi
            .iter()
            .map(|&b| if b == 0 { 4u64 } else { 16 })
            .sum::<u64>()
}

struct Leg<'a> {
    pool: &'a str,
    executor: &'a str,
    recipient: &'a str,
    sell_x: bool,
}

fn check_log(
    receipt: &Value,
    log: &Value,
    leg: &Leg<'_>,
    signature: &[u8],
    next_log: &mut u64,
) -> Result<()> {
    indexed_log(
        receipt,
        log,
        (leg.pool, leg.executor, leg.recipient),
        signature,
        next_log,
    )
}

fn indexed_log(
    receipt: &Value,
    log: &Value,
    (address, from, to): (&str, &str, &str),
    signature: &[u8],
    next_log: &mut u64,
) -> Result<()> {
    let topic = keccak256(signature);
    let indexed = |s: &str| format!("0x{:0>64}", &s[2..]);
    let topics = json!([format!("{topic:#x}"), indexed(from), indexed(to)]);
    if log["address"] != address
        || log["topics"] != topics
        || log.get("removed").is_some_and(|v| v != false)
        || number(&log["logIndex"])? != *next_log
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
    *next_log = next_log.checked_add(1).ok_or_else(bad)?;
    Ok(())
}

// Match the v2.1 decoder in chain-parser-go. Each bin credits the input
// net of protocol fees, with X in the low half of each packed word.
fn swaps(
    receipt: &Value,
    logs: &[Value],
    swap: &Leg<'_>,
    next_log: &mut u64,
) -> Result<(Amount, Amount)> {
    let (mut spent, mut received) = (0u128, 0u128);
    let mut previous = None;
    for log in logs {
        check_log(
            receipt,
            log,
            swap,
            b"Swap(address,address,uint24,bytes32,bytes32,uint24,bytes32,bytes32)",
            next_log,
        )?;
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
    if spent == 0 || received == 0 {
        return Err(bad());
    }
    Ok((Amount(spent.into()), Amount(received.into())))
}

/// An externally signed order in the same position as its transaction in the block.
pub struct Order<'a> {
    pub binding: &'a Value,
    pub fees: &'a LfjFees,
    pub signed: &'a str,
}

/// Reconcile one locally mined transaction. The block must contain exactly
/// that transaction, so unrelated changes cannot explain any balance delta.
pub fn reconcile(
    binding: &Value,
    fees: &LfjFees,
    signed: &str,
    observation: &Value,
) -> Result<Value> {
    isolated(
        Order {
            binding,
            fees,
            signed,
        },
        observation,
        false,
    )
}

/// Reconcile an isolated two-hop order. Even ExactIn must reproduce the
/// fixed quote as neither pool has been updated by an earlier transaction.
pub fn reconcile_mixed(
    binding: &Value,
    fees: &LfjFees,
    signed: &str,
    observation: &Value,
) -> Result<Value> {
    isolated(
        Order {
            binding,
            fees,
            signed,
        },
        observation,
        true,
    )
}

fn isolated(order: Order<'_>, observation: &Value, mixed: bool) -> Result<Value> {
    let mut reports = check(
        &[order],
        observation,
        std::slice::from_ref(observation),
        true,
        mixed,
        false,
    )
    .map_err(|_| bad())?
    .reports;
    reports.pop().ok_or_else(bad)
}

/// Reconcile a local block of single-pool LFJ or two-hop LFJ/V3 orders. Each
/// row projects the same block boundary balances onto the addresses it uses.
/// Unknown or omitted transactions cannot be attributed to a swap.
pub fn reconcile_block(orders: &[Order<'_>], observation: &Value) -> Result<Vec<Value>> {
    Ok(reconcile_linked_block(orders, observation, false)?.reports)
}

/// The key identifies an account slot (including asset and role), not an
/// order. This lets a journal check a slot after intervening untouched blocks.
pub struct BlockSettlement {
    pub reports: Vec<Value>,
    pub boundaries: BTreeMap<String, [Amount; 2]>,
}

/// For a local chain pinned to one executor and quote snapshot. Only set
/// `traded` after a successful swap in the retained prefix of that chain.
pub fn reconcile_linked_block(
    orders: &[Order<'_>],
    observation: &Value,
    traded: bool,
) -> Result<BlockSettlement> {
    let rows = observation["rows"].as_array().ok_or_else(bad)?;
    let mixed = orders
        .first()
        .is_some_and(|order| order.binding.get("lfj_first").is_some());
    check(orders, observation, rows, false, mixed, traded).map_err(|_| bad())
}

struct Cursor<'a> {
    block: &'a Value,
    gas_used: u64,
    next_log: u64,
    index: usize,
}

struct Execution {
    swap: Swap,
    intermediate: Option<mixed::Intermediate>,
    nonce: u64,
    success: bool,
    cost: evm_native_cost::NativeCost,
    gas: u64,
}

impl<'a> Cursor<'a> {
    fn new(block: &'a Value, count: usize) -> Result<Self> {
        if count == 0
            || block["transactions"].as_array().ok_or_else(bad)?.len() != count
            || data::<32>(&block["hash"])? == [0; 32]
            || number(&block["number"])? == 0
        {
            return Err(bad());
        }
        Ok(Self {
            block,
            gas_used: 0,
            next_log: 0,
            index: 0,
        })
    }

    fn finish(self) -> Result<()> {
        if self.gas_used != number(&self.block["gasUsed"])? {
            return Err(bad());
        }
        Ok(())
    }

    fn execute(
        &mut self,
        swap: Swap,
        nonce: u64,
        fees: &LfjFees,
        transaction: &Value,
        receipt: &Value,
    ) -> Result<Execution> {
        let block = self.block;
        let tx_hash = text(&receipt["transactionHash"])?;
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
        if number(&block["timestamp"])? > swap.deadline
            || block["transactions"][self.index] != tx_hash
            || number(&block["gasLimit"])?
                < self.gas_used.checked_add(fees.gas_limit).ok_or_else(bad)?
            || gas < swap.intrinsic
            || !matches!(receipt.get("contractAddress"), Some(Value::Null))
            || number(&receipt["cumulativeGasUsed"])?
                != self.gas_used.checked_add(gas).ok_or_else(bad)?
            || quantity(&receipt["effectiveGasPrice"])? != cost.effective_gas_price
        {
            return Err(bad());
        }
        for v in [transaction, receipt] {
            if v["blockHash"] != block["hash"]
                || v["blockNumber"] != block["number"]
                || number(&v["transactionIndex"])? != self.index as u64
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
        if !success && !receipt["logs"].as_array().ok_or_else(bad)?.is_empty() {
            return Err(bad());
        }
        self.gas_used += gas;
        self.index += 1;
        Ok(Execution {
            swap,
            intermediate: None,
            nonce,
            success,
            cost,
            gas,
        })
    }
}

fn check(
    orders: &[Order<'_>],
    observation: &Value,
    rows: &[Value],
    single: bool,
    mixed: bool,
    mut traded: bool,
) -> Result<BlockSettlement> {
    if orders.len() != rows.len() || orders.len() > MAX_BLOCK_ORDERS {
        return Err(bad());
    }
    let block = &observation["block"];
    let mut cursor = Cursor::new(block, orders.len())?;
    let mut executions = Vec::with_capacity(rows.len());
    for (order, row) in orders.iter().zip(rows) {
        for key in ["executor", "pool_state_hashes"] {
            if order.binding[key] != orders[0].binding[key] {
                return Err(bad());
            }
        }
        let execution = if mixed {
            mixed::execute(order, row, &mut cursor, traded)?
        } else {
            let swap = decode(order.binding)?;
            let receipt = &row["receipt"];
            let nonce = authenticated_lfj_call(
                &swap.tx,
                order.fees,
                text(&receipt["transactionHash"])?,
                order.signed,
            )?
            .nonce;
            let execution =
                cursor.execute(swap, nonce, order.fees, &row["transaction"], receipt)?;
            if execution.success {
                let swap = &execution.swap;
                let leg = Leg {
                    pool: PAIR,
                    executor: &swap.tx.to,
                    recipient: &swap.recipient,
                    sell_x: swap.sell_x,
                };
                let (spent, received) = swaps(
                    receipt,
                    receipt["logs"].as_array().ok_or_else(bad)?,
                    &leg,
                    &mut cursor.next_log,
                )?;
                if spent != swap.input || received != swap.output {
                    return Err(bad());
                }
            }
            execution
        };
        traded |= execution.success;
        executions.push(execution);
        // Ganache may expose transaction-local indices in its receipt RPC.
        // If preserved separately, check them in addition to global eth_getLogs order.
        if let Some(indices) = row.get("receiptLogIndices") {
            let indices = indices.as_array().ok_or_else(bad)?;
            if indices.len() != row["receipt"]["logs"].as_array().ok_or_else(bad)?.len() {
                return Err(bad());
            }
            for (i, index) in indices.iter().enumerate() {
                if number(index)? != i as u64 {
                    return Err(bad());
                }
            }
        }
    }
    cursor.finish()?;
    let boundaries = ledger::reconcile(&executions, rows)?;

    let digest = hash(observation)?;
    let mut reports = Vec::with_capacity(rows.len());
    for (i, execution) in executions.into_iter().enumerate() {
        reports.push(execution.report(
            orders[i].binding,
            block,
            &digest,
            if single { None } else { Some(i) },
        ));
    }
    Ok(BlockSettlement {
        reports,
        boundaries,
    })
}

impl Execution {
    fn report(&self, binding: &Value, block: &Value, digest: &str, index: Option<usize>) -> Value {
        let Self {
            swap,
            success,
            cost,
            gas,
            ..
        } = self;
        let zero = Amount::zero();
        let (spent, received) = if *success {
            (&swap.input, &swap.output)
        } else {
            (&zero, &zero)
        };
        let mut report = json!({
            "scope":if index.is_none() {"LOCAL_SINGLE_TRANSACTION_BLOCK"} else {"LOCAL_LFJ_BLOCK"}, "finalized":false,
            "bindingHash":binding["binding_hash"],"transactionHash":block["transactions"][index.unwrap_or(0)],
            "blockHash":block["hash"],"observationHash":digest,
            "status": if *success {"SUCCEEDED"} else {"REVERTED"},
            "spent":spent,"received":received,"gasUsed":gas.to_string(),
            "nativeFee":cost.execution_fee,"effectiveGasPrice":cost.effective_gas_price
        });
        if let Some(i) = index {
            report["transactionIndex"] = json!(i.to_string());
        }
        if let Some(mid) = &self.intermediate {
            if index.is_some() {
                report["scope"] = json!("LOCAL_LFJ_V3_BLOCK");
            }
            report["intermediateDelivered"] = json!(mid.delivered);
            report["intermediateSpent"] = json!(mid.spent);
            report["intermediateSurplus"] = json!(mid.surplus);
        }
        report
    }
}
