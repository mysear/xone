//! Fixed-block fee estimate for the exact unsigned Base split envelope.
//! Neither the account nonce nor the estimate covers pending transactions.
use super::{
    base_split_rpc, data, quantity, selector, uint64, BaseSplitObservation, Rpc, SwapGasEstimate,
    BASE_SPLIT_GAS_LIMIT,
};
use crate::{
    evm::{self, decimal_u64, Eip1559Transaction},
    evm_native_cost,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Instant;
use xone_domain::{err, Amount, Result, SnapshotRef};
use xone_execution_plan::{base_v3_split::BoundSwap, Transaction};

pub(super) const GAS_PRICE_ORACLE: &str = "0x420000000000000000000000000000000000000f";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BaseSplitFees {
    #[serde(with = "decimal_u64")]
    pub gas_limit: u64,
    pub max_fee_per_gas: Amount,
    pub max_priority_fee_per_gas: Amount,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseSplitFeeEstimate {
    pub unsigned_transaction: String,
    #[serde(with = "decimal_u64")]
    pub nonce: u64,
    #[serde(with = "decimal_u64")]
    pub gas_limit: u64,
    pub max_fee_per_gas: Amount,
    pub max_priority_fee_per_gas: Amount,
    #[serde(with = "decimal_u64")]
    pub gas_units: u64,
    pub base_fee_per_gas: Amount,
    pub priority_fee_per_gas: Amount,
    pub base_fee: Amount,
    pub priority_fee: Amount,
    pub l1_data_fee: Amount,
    pub operator_fee: Amount,
    pub total_fee: Amount,
    pub native_balance: Amount,
    pub native_balance_covers_estimate: bool,
}

pub async fn estimate_base_v3_split(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &BoundSwap,
    quoted_input: &Amount,
    quoted_output: &Amount,
    fees: &BaseSplitFees,
    deadline: Instant,
) -> Result<BaseSplitObservation> {
    base_split_rpc(
        url,
        genesis_hash,
        snapshot,
        bound,
        Some((quoted_input, quoted_output)),
        Some((fees, None)),
        deadline,
    )
    .await
}

async fn pinned(rpc: &mut Rpc, method: &str, input: Value, control: &Value) -> Result<Value> {
    rpc.require_unknown_block(method, json!([input, control]))
        .await?;
    rpc.call(method, json!([input, rpc.anchor])).await
}

impl BaseSplitFees {
    pub(super) async fn prepare(
        &self,
        rpc: &mut Rpc,
        tx: &Transaction,
        header: &Value,
        control: &Value,
    ) -> Result<Eip1559Transaction> {
        if self.gas_limit < evm::intrinsic_gas_lower_bound(&tx.data)?
            || self.gas_limit > BASE_SPLIT_GAS_LIMIT.min(uint64(&header["gasLimit"])?)
            || self.max_priority_fee_per_gas > self.max_fee_per_gas
            || self.max_fee_per_gas < quantity(&header["baseFeePerGas"])?
        {
            return Err(err("BASE_V3_SPLIT_FEE_LIMIT"));
        }
        evm_native_cost::reserve(self.gas_limit, &self.max_fee_per_gas)?;
        let nonce =
            uint64(&pinned(rpc, "eth_getTransactionCount", json!(tx.from), control).await?)?;
        if nonce == u64::MAX {
            return Err(err("BASE_V3_SPLIT_NONCE_EXHAUSTED"));
        }
        Ok(self.envelope(8453, tx, nonce))
    }

    pub(super) fn envelope(
        &self,
        chain_id: u64,
        tx: &Transaction,
        nonce: u64,
    ) -> Eip1559Transaction {
        Eip1559Transaction {
            chain_id,
            nonce,
            gas_limit: self.gas_limit,
            max_fee_per_gas: self.max_fee_per_gas.clone(),
            max_priority_fee_per_gas: self.max_priority_fee_per_gas.clone(),
            from: tx.from.clone(),
            to: tx.to.clone(),
            value: tx.value.clone(),
            data: tx.data.clone(),
        }
    }
}

pub(super) async fn oracle(rpc: &mut Rpc, calldata: String, control: &Value) -> Result<Amount> {
    let call = json!({"from":rpc.caller,"to":GAS_PRICE_ORACLE,"data":calldata});
    let result = pinned(rpc, "eth_call", call, control).await?;
    Amount::from_be_bytes(&data(&result, Some(32))?)
}

// getL1Fee takes the unsigned envelope including its type prefix. Signature
// overhead is added by the oracle, never by the caller.
pub(super) fn l1_calldata(unsigned: &str) -> (String, usize) {
    let payload = &unsigned[2..];
    let length = payload.len() / 2;
    let width = payload.len().div_ceil(64) * 64;
    (
        format!(
            "{}{:064x}{length:064x}{payload:0<width$}",
            selector("getL1Fee(bytes)"),
            32
        ),
        length,
    )
}

pub(super) async fn estimate(
    rpc: &mut Rpc,
    tx: Eip1559Transaction,
    gas: &SwapGasEstimate,
    control: &Value,
) -> Result<BaseSplitFeeEstimate> {
    let cost = evm_native_cost::measured_native_cost(
        gas.gas_units,
        tx.gas_limit,
        &gas.base_fee_per_gas,
        &tx.max_fee_per_gas,
        Some(&tx.max_priority_fee_per_gas),
    )?;
    let native_balance = quantity(&pinned(rpc, "eth_getBalance", json!(tx.from), control).await?)?;
    let unsigned_transaction = evm::unsigned(&tx)?;
    let l1_data_fee = oracle(rpc, l1_calldata(&unsigned_transaction).0, control).await?;
    let operator_fee = oracle(
        rpc,
        format!(
            "{}{:064x}",
            selector("getOperatorFee(uint256)"),
            gas.gas_units
        ),
        control,
    )
    .await?;
    let total_fee = Amount::checked(&cost.execution_fee.0 + &l1_data_fee.0 + &operator_fee.0)?;
    Ok(BaseSplitFeeEstimate {
        unsigned_transaction,
        nonce: tx.nonce,
        gas_limit: tx.gas_limit,
        max_fee_per_gas: tx.max_fee_per_gas,
        max_priority_fee_per_gas: tx.max_priority_fee_per_gas,
        gas_units: gas.gas_units,
        base_fee_per_gas: gas.base_fee_per_gas.clone(),
        priority_fee_per_gas: Amount(&cost.effective_gas_price.0 - &gas.base_fee_per_gas.0),
        base_fee: cost.base_fee_burned,
        priority_fee: cost.priority_fee_paid,
        l1_data_fee,
        operator_fee,
        native_balance_covers_estimate: native_balance >= total_fee,
        native_balance,
        total_fee,
    })
}
