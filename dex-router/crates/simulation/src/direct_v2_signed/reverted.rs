//! Single-transaction block accounting for the isolated EVM. The caller must
//! authenticate the two headers and fetch the snapshots at those exact hashes.
use super::{canonical, verify_inner, Checked, Review, Verified, MAX_WIRE};
use crate::op_transaction::type2_signature;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use xone_domain::{err, Amount, Result};

const MISMATCH: &str = "DIRECT_V2_REVERT_MISMATCH";

#[derive(Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub(super) struct State {
    block_hash: String,
    nonce: String,
    pub(super) native: Amount,
    pub(super) payer: Amount,
    pub(super) recipient: Amount,
    pub(super) allowance: Amount,
    pub(super) pool_in: Amount,
    pub(super) pool_out: Amount,
    pub(super) held_in: Amount,
    pub(super) held_out: Amount,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExecutionEvidence {
    pub(super) receipt: Value,
    transaction: Value,
    block: Value,
    parent: Value,
    pub(super) before: State,
    pub(super) after: State,
}

pub type RevertEvidence = ExecutionEvidence;

#[derive(Serialize)]
pub struct Reverted {
    #[serde(flatten)]
    pub fees: Verified,
    pub status: &'static str,
    pub expired: bool,
    pub spent: Amount,
    pub received: Amount,
    pub native_debit: Amount,
    pub debit_scope: &'static str,
}

/// Never use the modeled OP gross charge as a measured Ganache balance delta.
pub fn verify_revert(review: &Review, evidence: &RevertEvidence) -> Result<Reverted> {
    let checked = verify_inner(review, true)?;
    evidence.validate(review, &checked)?;
    let ExecutionEvidence {
        before,
        after,
        receipt,
        ..
    } = evidence;
    // An approval may change between preparation and mining. Recheck the
    // runtime policy at the parent, allowing legitimate revocation to zero.
    checked
        .policy
        .validate_funding(review.chain_id, &before.allowance)
        .map_err(|_| err(MISMATCH))?;
    if receipt["status"] != "0x0"
        || receipt["logs"] != json!([])
        || receipt["logsBloom"] != format!("0x{}", "00".repeat(256))
        || before.payer != after.payer
        || before.recipient != after.recipient
        || before.allowance != after.allowance
        || before.pool_in != after.pool_in
        || before.pool_out != after.pool_out
        || before.held_in != after.held_in
        || before.held_out != after.held_out
    {
        return Err(err(MISMATCH));
    }
    let Checked { fees, expired, .. } = checked;
    Ok(Reverted {
        native_debit: fees.execution_fee.clone(),
        debit_scope: "ISOLATED_EXECUTION_FEE_ONLY",
        fees,
        status: "REVERTED",
        expired,
        spent: Amount::zero(),
        received: Amount::zero(),
    })
}

fn number(value: &Value) -> Result<u64> {
    let text = value.as_str().ok_or_else(|| err(MISMATCH))?;
    let n = text
        .strip_prefix("0x")
        .filter(|s| s.len() <= 16)
        .and_then(|s| u64::from_str_radix(s, 16).ok())
        .ok_or_else(|| err(MISMATCH))?;
    if text != format!("0x{n:x}") {
        return Err(err(MISMATCH));
    }
    Ok(n)
}

fn valid_hash(hash: &str) -> bool {
    hash.len() == 66 && canonical(hash, 32).is_some_and(|b| b.iter().any(|&x| x != 0))
}

impl ExecutionEvidence {
    pub(super) fn validate(&self, review: &Review, checked: &Checked) -> Result<()> {
        let tx = checked
            .prepared
            .transaction
            .as_ref()
            .ok_or_else(|| err(MISMATCH))?;
        let price = &checked.price;
        let fee = &checked.fees.execution_fee;
        let Self {
            block,
            parent,
            transaction,
            receipt,
            before,
            after,
        } = self;
        let gas = review.gas_used;
        if !valid_hash(&before.block_hash)
            || !valid_hash(&after.block_hash)
            || before.block_hash == after.block_hash
            || parent["hash"] != before.block_hash
            || block["parentHash"] != before.block_hash
            || block["hash"] != after.block_hash
            || number(&parent["number"])?.checked_add(1) != Some(number(&block["number"])?)
            || number(&parent["timestamp"])? > review.block_time
            || number(&block["timestamp"])? != review.block_time
            || block["baseFeePerGas"] != format!("0x{:x}", review.base_fee_per_gas.0)
            || number(&block["gasUsed"])? != gas
            || number(&block["gasLimit"])? < tx.gas_limit
            || block["transactions"] != json!([review.transaction_hash])
        {
            return Err(err(MISMATCH));
        }
        for row in [transaction, receipt] {
            if row["blockHash"] != after.block_hash
                || row["blockNumber"] != block["number"]
                || row["transactionIndex"] != "0x0"
                || row["type"] != "0x2"
                || row["from"] != tx.from
                || row["to"] != tx.to
            {
                return Err(err(MISMATCH));
            }
        }
        let effective = format!("0x{:x}", price.0);
        if receipt["transactionHash"] != review.transaction_hash
            || receipt.get("contractAddress") != Some(&Value::Null)
            || receipt["logsBloom"] != block["logsBloom"]
            || receipt["effectiveGasPrice"] != effective
            || number(&receipt["gasUsed"])? != gas
            || number(&receipt["cumulativeGasUsed"])? != gas
            || transaction["hash"] != review.transaction_hash
            || transaction["gasPrice"] != effective
            || transaction["input"] != tx.data
            || transaction.get("data").is_some_and(|d| d != &tx.data)
        {
            return Err(err(MISMATCH));
        }
        let expected = tx.rpc_parameters();
        for key in [
            "chainId",
            "nonce",
            "gas",
            "value",
            "accessList",
            "maxFeePerGas",
            "maxPriorityFeePerGas",
        ] {
            if transaction[key] != expected[key] {
                return Err(err(MISMATCH));
            }
        }
        let wire = canonical(&review.signed_transaction, MAX_WIRE).ok_or_else(|| err(MISMATCH))?;
        let [v, r, s] = type2_signature(&wire)?;
        if transaction["v"] != format!("0x{v:x}")
            || transaction
                .get("yParity")
                .is_some_and(|p| p != &transaction["v"])
        {
            return Err(err(MISMATCH));
        }
        for (key, scalar) in [("r", r), ("s", s)] {
            if transaction[key] != format!("0x{scalar:x}")
                && transaction[key] != format!("0x{scalar:064x}")
            {
                return Err(err(MISMATCH));
            }
        }
        if before.nonce != tx.nonce.to_string()
            || after.nonce
                != tx
                    .nonce
                    .checked_add(1)
                    .ok_or_else(|| err(MISMATCH))?
                    .to_string()
            || before.native.0 != &after.native.0 + &fee.0
        {
            return Err(err(MISMATCH));
        }
        Ok(())
    }
}
