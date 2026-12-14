//! Reconcile one externally signed C-Chain type-2 swap at any block index.
//! The caller verifies block identity, transaction and receipt roots, gas
//! deltas, global log indices and deployed code. Amounts here come from
//! transfer and swap events, not a state proof or whole-block balance delta.
use super::{
    bad, data, decimal, decode, digits, evm_native_cost, indexed_log, json, ledger, mixed, number,
    quantity, swaps, text, Amount, Leg, Result, Swap, Value, USDC,
};
use crate::op_transaction::authenticate_evm_user;
use revm::primitives::{keccak256, Address, TxKind, B256};
use xone_execution_plan::{lfj_v3::BoundSwap, Transaction};

const APPROVAL: &[u8] = b"Approval(address,address,uint256)";
const HELICON: u64 = 1_790_089_200;
const MAX_SWAP_WIRE: usize = 512;

struct Route {
    swap: Swap,
    mixed: Option<(BoundSwap, bool)>,
}

fn route(binding: &Value) -> Result<Route> {
    if binding.get("lfj_first").is_some() {
        let bound: BoundSwap = serde_json::from_value(binding.clone()).map_err(|_| bad())?;
        // Require a nonzero deadline. Inclusion time applies to success only.
        let (swap, exact_in) = mixed::decode(&bound, 1)?;
        Ok(Route {
            swap,
            mixed: Some((bound, exact_in)),
        })
    } else {
        let swap = decode(binding)?;
        if swap.tx.chain_key != "evm:43114" || swap.tx.value != Amount::zero() {
            return Err(bad());
        }
        Ok(Route { swap, mixed: None })
    }
}

/// Addresses for independent account reads, derived from the authenticated
/// call layout and pinned pools even for a reverted swap with no logs.
pub struct ReceiptAccounts {
    pub caller: String,
    pub recipient: String,
    pub executor: String,
    pub sell: &'static str,
    pub buy: &'static str,
    pub first: &'static str,
    pub last: &'static str,
    pub intermediate: Option<&'static str>,
}

pub fn receipt_accounts(binding: &Value) -> Result<ReceiptAccounts> {
    let Route { swap, mixed } = route(binding).map_err(|_| bad())?;
    let pools = ledger::route(swap.sell_x, mixed.is_some());
    Ok(ReceiptAccounts {
        caller: swap.tx.from,
        recipient: swap.recipient,
        executor: swap.tx.to,
        sell: pools.sell,
        buy: pools.buy,
        first: pools.first,
        last: pools.last,
        intermediate: mixed.is_some().then_some(USDC),
    })
}

/// Check the self-contained call and commitment before making any RPC.
pub fn validate_receipt_binding(binding: &Value) -> Result<()> {
    route(binding).map(drop).map_err(|_| bad())
}

struct Logs<'a> {
    receipt: &'a Value,
    remaining: &'a [Value],
    next: u64,
}

impl<'a> Logs<'a> {
    fn pop(&mut self) -> Result<&'a Value> {
        let (head, rest) = self.remaining.split_first().ok_or_else(bad)?;
        self.remaining = rest;
        Ok(head)
    }

    fn token(&mut self, token: &str, from: &str, to: &str, event: &[u8]) -> Result<Amount> {
        let log = self.pop()?;
        indexed_log(self.receipt, log, (token, from, to), event, &mut self.next)?;
        Amount::from_be_bytes(&data::<32>(&log["data"])?)
    }

    fn transfer(&mut self, token: &str, from: &str, to: &str) -> Result<Amount> {
        self.token(token, from, to, b"Transfer(address,address,uint256)")
    }

    fn input(&mut self, token: &str, payer: &str, leg: &Leg<'_>) -> Result<Amount> {
        // Some transferFrom implementations emit the resulting allowance
        // before the Transfer, others after it. Direct transfers never do.
        let approval = format!("{:#x}", keccak256(APPROVAL));
        let approved = |logs: &Self| {
            payer != leg.executor
                && logs
                    .remaining
                    .first()
                    .is_some_and(|log| log["topics"][0] == approval)
        };
        let before = approved(self);
        if before {
            self.token(token, payer, leg.executor, APPROVAL)?;
        }
        let spent = self.transfer(token, payer, leg.pool)?;
        if !before && approved(self) {
            self.token(token, payer, leg.executor, APPROVAL)?;
        }
        Ok(spent)
    }

    fn leg(
        &mut self,
        leg: Leg<'_>,
        payer: &str,
        sell: &str,
        buy: &str,
    ) -> Result<(Amount, Amount)> {
        let (paid, received, amounts) = if leg.pool == mixed::UNI {
            // V3 delivers first and collects payment in the callback.
            let received = self.transfer(buy, leg.pool, leg.recipient)?;
            let paid = self.input(sell, payer, &leg)?;
            let log = self.pop()?;
            let amounts = mixed::v3_swap(self.receipt, log, &leg, &mut self.next)?;
            (paid, received, amounts)
        } else {
            let paid = self.input(sell, payer, &leg)?;
            let count = self
                .remaining
                .iter()
                .take_while(|log| log["address"] == leg.pool)
                .count();
            let (bins, rest) = self.remaining.split_at(count);
            self.remaining = rest;
            let amounts = swaps(self.receipt, bins, &leg, &mut self.next)?;
            let received = self.transfer(buy, leg.pool, leg.recipient)?;
            (paid, received, amounts)
        };
        if amounts.0 != paid || amounts.1 != received {
            return Err(bad());
        }
        Ok(amounts)
    }

    fn execute(&mut self, route: &mut Route, minimum: &Amount) -> Result<mixed::Intermediate> {
        let swap = &mut route.swap;
        let executor = swap.tx.to.as_str();
        let caller = swap.tx.from.as_str();
        let recipient = swap.recipient.as_str();
        let ledger::Route {
            sell,
            buy,
            first,
            last,
        } = ledger::route(swap.sell_x, route.mixed.is_some());
        if let Some((bound, exact_in)) = &route.mixed {
            let incoming = self.leg(
                Leg {
                    pool: first,
                    executor,
                    recipient: executor,
                    sell_x: true,
                },
                caller,
                sell,
                USDC,
            )?;
            let outgoing = self.leg(
                Leg {
                    pool: last,
                    executor,
                    recipient,
                    sell_x: false,
                },
                executor,
                USDC,
                buy,
            )?;
            if bound.intermediate_surplus != Amount::zero()
                && self.transfer(USDC, executor, caller)? != bound.intermediate_surplus
            {
                return Err(bad());
            }
            mixed::settle(bound, swap, *exact_in, incoming, outgoing)
        } else {
            let (paid, received) = self.leg(
                Leg {
                    pool: first,
                    executor,
                    recipient,
                    sell_x: swap.sell_x,
                },
                caller,
                sell,
                buy,
            )?;
            // The single-pool executor commits to the payment and minimum,
            // not the snapshot's rounded-up delivery.
            if paid != swap.input || received < *minimum {
                return Err(bad());
            }
            swap.output = received;
            Ok(empty())
        }
    }
}

fn empty() -> mixed::Intermediate {
    mixed::Intermediate {
        delivered: Amount::zero(),
        spent: Amount::zero(),
        surplus: Amount::zero(),
    }
}

struct SignedTerms {
    nonce: u64,
    gas_limit: u64,
    cap: Amount,
    priority: Amount,
}

impl SignedTerms {
    fn summary(&self) -> Value {
        json!({
            "nonce": self.nonce.to_string(), "gasLimit": self.gas_limit.to_string(),
            "maxFeePerGas": self.cap, "maxPriorityFeePerGas": self.priority
        })
    }
}

fn signed_terms(
    tx: &Transaction,
    intrinsic: u64,
    hash: &Value,
    wire: &[u8],
) -> Result<SignedTerms> {
    let user = authenticate_evm_user(
        43114,
        B256::from(data::<32>(hash)?),
        Address::from(data::<20>(&json!(tx.from))?),
        wire,
        MAX_SWAP_WIRE,
    )?;
    let env = user.environment();
    if user.transaction_type() != 2
        || env.transact_to != TxKind::Call(Address::from(data::<20>(&json!(tx.to))?))
        || !env.access_list.is_empty()
        || !env.value.is_zero()
        || env.gas_limit < intrinsic
        || tx.data != format!("0x{}", hex::encode(&env.data))
    {
        return Err(bad());
    }
    Ok(SignedTerms {
        nonce: env.nonce.ok_or_else(bad)?,
        gas_limit: env.gas_limit,
        cap: Amount::from_be_bytes(&env.gas_price.to_be_bytes::<32>())?,
        priority: Amount::from_be_bytes(
            &env.gas_priority_fee.ok_or_else(bad)?.to_be_bytes::<32>(),
        )?,
    })
}

/// Authenticate the pending wire against the same call as an included swap.
/// Signed fee limits imply neither inclusion nor an actual execution charge.
pub fn reconcile_pending(tx_hash: &str, wire: &str, binding: &Value) -> Result<Value> {
    let route = route(binding).map_err(|_| bad())?;
    pending_terms(&route.swap.tx, route.swap.intrinsic, tx_hash, wire)
}

fn pending_terms(tx: &Transaction, intrinsic: u64, tx_hash: &str, wire: &str) -> Result<Value> {
    if tx_hash.len() != 66 || wire.len() > 2 + 2 * MAX_SWAP_WIRE {
        return Err(bad());
    }
    let bytes = hex::decode(digits(&json!(wire))?).map_err(|_| bad())?;
    let terms = signed_terms(tx, intrinsic, &json!(tx_hash), &bytes).map_err(|_| bad())?;
    evm_native_cost::reserve(terms.gas_limit, &terms.cap).map_err(|_| bad())?;
    Ok(terms.summary())
}

/// Reconcile an included external swap. Expired transactions can revert
/// and charge gas, but can never be reported as successful.
pub fn reconcile_receipt(
    block: &Value,
    receipt: &Value,
    wire: &[u8],
    binding: &Value,
) -> Result<Value> {
    check(block, receipt, wire, binding).map_err(|_| bad())
}

fn included(
    block: &Value,
    receipt: &Value,
    wire: &[u8],
    tx: &Transaction,
    intrinsic: u64,
) -> Result<(bool, SignedTerms, u64, evm_native_cost::NativeCost)> {
    let index = usize::try_from(number(&receipt["transactionIndex"])?).map_err(|_| bad())?;
    let success = match text(&receipt["status"])? {
        "0x1" => true,
        "0x0" => false,
        _ => return Err(bad()),
    };
    let terms = signed_terms(tx, intrinsic, &receipt["transactionHash"], wire)?;
    let gas = number(&receipt["gasUsed"])?;
    let timestamp = number(&block["timestamp"])?;
    let cumulative = number(&receipt["cumulativeGasUsed"])?;
    let previous = cumulative.checked_sub(gas).ok_or_else(bad)?;
    let base = quantity(&block["baseFeePerGas"])?;
    let cost = evm_native_cost::measured_native_cost(
        gas,
        terms.gas_limit,
        &base,
        &terms.cap,
        Some(&terms.priority),
    )?;
    if block["transactions"][index] != receipt["transactionHash"]
        || block["hash"] != receipt["blockHash"]
        || block["number"] != receipt["blockNumber"]
        || receipt["type"] != "0x2"
        || receipt["from"] != tx.from
        || receipt["to"] != tx.to
        || !matches!(receipt.get("contractAddress"), Some(Value::Null))
        || gas < intrinsic
        || (index == 0) != (previous == 0)
        || previous.checked_add(terms.gas_limit).ok_or_else(bad)? > number(&block["gasLimit"])?
        // Under Helicon SAE the transaction block's gasUsed does not
        // bound its receipts. The caller verifies the settling window.
        || (timestamp < HELICON && cumulative > number(&block["gasUsed"])?)
        || quantity(&receipt["effectiveGasPrice"])? != cost.effective_gas_price
    {
        return Err(bad());
    }
    Ok((success, terms, gas, cost))
}

/// A single ABI encoding for matching both pending and mined approvals.
pub struct ApprovalCall<'a> {
    tx: Transaction,
    intrinsic: u64,
    spender: &'a str,
    amount: &'a Amount,
}

impl<'a> ApprovalCall<'a> {
    pub fn new(owner: &str, token: &str, spender: &'a str, amount: &'a Amount) -> Result<Self> {
        for address in [owner, token, spender] {
            super::validate_address(address)?;
        }
        let mut abi = Vec::with_capacity(68);
        abi.extend_from_slice(&keccak256(b"approve(address,uint256)")[..4]);
        abi.extend_from_slice(&[0; 12]);
        abi.extend_from_slice(&data::<20>(&json!(spender))?);
        abi.extend_from_slice(&amount.to_be_bytes()?);
        let tx = Transaction {
            chain_key: "evm:43114".into(),
            from: owner.into(),
            to: token.into(),
            data: format!("0x{}", hex::encode(&abi)),
            value: Amount::zero(),
        };
        Ok(Self {
            tx,
            intrinsic: super::intrinsic(&abi),
            spender,
            amount,
        })
    }

    pub fn transaction(&self) -> &Transaction {
        &self.tx
    }

    pub fn pending(&self, hash: &str, wire: &str) -> Result<Value> {
        pending_terms(&self.tx, self.intrinsic, hash, wire)
    }

    /// Match the signed approve calldata, receipt and sole allowed event. The
    /// block-end allowance is a separate read because later swaps can consume it.
    pub fn included(
        &self,
        block: &Value,
        receipt: &Value,
        wire: &[u8],
        include_terms: bool,
    ) -> Result<(bool, Value)> {
        let (success, terms, gas, cost) = included(block, receipt, wire, &self.tx, self.intrinsic)?;
        match (
            success,
            receipt["logs"].as_array().ok_or_else(bad)?.as_slice(),
        ) {
            (true, [log]) => {
                let mut next = number(&log["logIndex"])?;
                indexed_log(
                    receipt,
                    log,
                    (&self.tx.to, &self.tx.from, self.spender),
                    APPROVAL,
                    &mut next,
                )?;
                if data::<32>(&log["data"])? != self.amount.to_be_bytes()? {
                    return Err(bad());
                }
            }
            (false, []) => {}
            _ => return Err(bad()),
        }
        let mut settlement = if include_terms {
            terms.summary()
        } else {
            json!({"nonce":terms.nonce.to_string()})
        };
        settlement["gasUsed"] = json!(gas.to_string());
        settlement["effectiveGasPrice"] = json!(cost.effective_gas_price);
        settlement["fee"] = json!(cost.execution_fee);
        Ok((success, settlement))
    }
}

fn check(block: &Value, receipt: &Value, wire: &[u8], binding: &Value) -> Result<Value> {
    let mut route = route(binding)?;
    let swap = &route.swap;
    let (success, terms, gas, cost) = included(block, receipt, wire, &swap.tx, swap.intrinsic)?;
    if success && number(&block["timestamp"])? > swap.deadline {
        return Err(bad());
    }
    let remaining = receipt["logs"].as_array().ok_or_else(bad)?;
    let mut logs = Logs {
        receipt,
        remaining,
        next: remaining
            .first()
            .map(|l| number(&l["logIndex"]))
            .transpose()?
            .unwrap_or_default(),
    };
    let mid = if success {
        logs.execute(&mut route, &decimal(&binding["min_output"])?)?
    } else {
        empty()
    };
    if !logs.remaining.is_empty() {
        return Err(bad());
    }
    Ok(json!({
        "status": if success { "SUCCESS" } else { "REVERTED" },
        "spent": if success { route.swap.input } else { Amount::zero() },
        "received": if success { route.swap.output } else { Amount::zero() },
        "intermediateDelivered": mid.delivered, "intermediateSpent": mid.spent,
        "intermediateSurplus": mid.surplus, "nonce": terms.nonce.to_string(),
        "gasUsed": gas.to_string(), "effectiveGasPrice": cost.effective_gas_price, "nativeFee": cost.execution_fee
    }))
}
