//! Verify a signed DirectV2 envelope against an independently retained
//! preparation. The caller authenticates the block, gas measurement, active
//! Jovian rules and deposit inclusion. This module never broadcasts.
use crate::op_transaction::{authenticate_prepared, canonical};
use revm::primitives::keccak256;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use xone_domain::{err, hash, Amount, Result};
use xone_execution_preparation::{
    evm::{self, FeeContext, FundingObservation, Preparation},
    evm_native_cost,
    evm_rpc::{
        base_split_deposit_parameters,
        direct_v2::{AllowanceMode, AllowancePolicy},
    },
    op_chain_cost as cost, op_packed_cost as packed,
};

const PREPARATION: &str = "DIRECT_V2_PREPARATION_MISMATCH";
const DEPOSIT: &str = "DIRECT_V2_DEPOSIT_MISMATCH";
const FEE: &str = "DIRECT_V2_FEE_MISMATCH";
const MAX_WIRE: usize = 512;

mod reverted;
mod settled;
pub use reverted::{verify_revert, RevertEvidence, Reverted};
pub use settled::{verify_settlement, Settled, SettlementEvidence};

#[derive(Deserialize)]
pub struct Cached {
    pub result: Value,
    pub funding: FundingObservation,
    pub fees: FeeContext,
}

// Intentionally no Debug or Serialize: signature bytes must stay local.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Review {
    pub preparation: Cached,
    pub preparation_hash: String,
    pub chain_id: u64,
    pub caller: String,
    pub transaction_hash: String,
    pub signed_transaction: String,
    pub gas_used: u64,
    pub base_fee_per_gas: Amount,
    pub block_time: u64,
    pub deposit: Option<String>,
    pub deposit_hash: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct OpFees {
    execution_reserve: Amount,
    l1_data_fee: Amount,
    l1_fee_upper_bound: Amount,
    operator_fee: Amount,
    total_reserve: Amount,
    oracle_code_sha256: String,
    fee_context_hash: String,
}

#[derive(Serialize)]
pub struct Verified {
    pub transaction_hash: String,
    pub allowance_mode: AllowanceMode,
    pub execution_fee: Amount,
    pub l1_data_fee: Amount,
    pub operator_fee: Amount,
    pub gross_charge: Amount,
    pub maximum_funding: Amount,
}

fn component(review: &Review) -> Result<(Preparation, Option<OpFees>, AllowancePolicy)> {
    let mut value = review.preparation.result.clone();
    let obj = value.as_object_mut().ok_or_else(|| err(PREPARATION))?;
    let digest = obj
        .remove("preparation_hash")
        .ok_or_else(|| err(PREPARATION))?;
    if digest != review.preparation_hash || hash(&value)? != review.preparation_hash {
        return Err(err(PREPARATION));
    }
    value["preparation_hash"] = digest;
    let obj = value.as_object_mut().ok_or_else(|| err(PREPARATION))?;
    // The caller retains the preparation digest independently of the receipt.
    // Missing policy must never silently downgrade to decrementing approvals.
    let policy: AllowancePolicy = serde_json::from_value(
        obj.remove("allowance_policy")
            .ok_or_else(|| err(PREPARATION))?,
    )
    .map_err(|_| err(PREPARATION))?;
    policy
        .validate(&review.preparation.funding.sell_token)
        .and_then(|_| {
            policy.validate_funding(review.chain_id, &review.preparation.funding.allowance)
        })
        .map_err(|_| err(PREPARATION))?;
    let fees = obj
        .remove("op_fees")
        .map(serde_json::from_value)
        .transpose()
        .map_err(|_| err(PREPARATION))?;
    let prepared = serde_json::from_value(value).map_err(|_| err(PREPARATION))?;
    Ok((prepared, fees, policy))
}

fn deposit_parameters(review: &Review) -> Result<packed::PackedParameters> {
    let bytes = review
        .deposit
        .as_deref()
        .and_then(|s| canonical(s, MAX_WIRE))
        .ok_or_else(|| err(DEPOSIT))?;
    let digest = format!("{:#x}", keccak256(&bytes));
    if review.deposit_hash.as_ref() != Some(&digest) {
        return Err(err(DEPOSIT));
    }
    base_split_deposit_parameters(&bytes, review.block_time).map_err(|_| err(DEPOSIT))
}

/// Review only the envelope and fees. Use verify_settlement or verify_revert
/// for independent checks of the execution outcome.
pub fn verify(review: &Review) -> Result<Verified> {
    verify_inner(review, false).map(|checked| checked.fees)
}

struct Checked {
    prepared: Preparation,
    policy: AllowancePolicy,
    fees: Verified,
    price: Amount,
    expired: bool,
}

fn verify_inner(review: &Review, allow_expiry: bool) -> Result<Checked> {
    let (p, op, policy) = component(review)?;
    let allowance_mode = policy.mode;
    let Cached { fees, funding, .. } = &review.preparation;
    let tx = p.transaction.as_ref().ok_or_else(|| err(PREPARATION))?;
    let unsigned = p
        .unsigned_transaction
        .as_deref()
        .ok_or_else(|| err(PREPARATION))?;
    if !p.ready
        || p.schema_version != 1
        || !p.blockers.is_empty()
        || p.signed
        || p.submitted
        || p.independent_production_verification
        || !matches!(review.chain_id, 56 | 8453 | 10)
        || tx.chain_id != review.chain_id
        || fees.chain_id != tx.chain_id
        || p.required_signers != [review.caller.as_str()]
        || tx.from != review.caller
        || tx.gas_limit != fees.gas_limit
        || tx.max_fee_per_gas != fees.max_fee_per_gas
        || tx.max_priority_fee_per_gas != fees.max_priority_fee_per_gas
        || tx.nonce != fees.nonce
        || tx.nonce != funding.pending_nonce
        || tx.value != Amount::zero()
        || tx.from != funding.caller
        || tx.to != funding.spender
        || p.snapshot_hash != funding.snapshot_hash
        || p.funding_observation_hash != hash(funding)?
        || funding.token_balance < p.required_input
        || funding.allowance < p.required_input
        || p.rpc_transaction != Some(tx.rpc_parameters())
        || evm::unsigned(tx)? != unsigned
        || tx.data.len() != 2 + 2 * (4 + 32 * 7)
        || !tx.data.starts_with("0x8fa8cf48")
        || review.signed_transaction.len() > 2 + MAX_WIRE * 2
    {
        return Err(err(PREPARATION));
    }
    authenticate_prepared(
        unsigned,
        &review.caller,
        &review.transaction_hash,
        &review.signed_transaction,
    )?;
    // DirectV2Swap accepts the final ABI word's deadline second inclusively.
    let deadline = tx
        .data
        .get(tx.data.len() - 64..)
        .and_then(|word| u64::from_str_radix(word, 16).ok())
        .ok_or_else(|| err("DIRECT_V2_DEADLINE"))?;
    let expired = review.block_time > deadline;
    if review.block_time == 0 || (expired && !allow_expiry) {
        return Err(err("DIRECT_V2_DEADLINE"));
    }
    if review.gas_used < evm::intrinsic_gas_lower_bound(&tx.data)?
        || p.max_network_fee > fees.max_network_fee
        || p.max_network_fee > funding.native_balance
    {
        return Err(err(FEE));
    }
    let native = evm_native_cost::measured_native_cost(
        review.gas_used,
        tx.gas_limit,
        &review.base_fee_per_gas,
        &tx.max_fee_per_gas,
        Some(&tx.max_priority_fee_per_gas),
    )
    .map_err(|_| err(FEE))?;
    if tx.chain_id == 56 {
        if op.is_some()
            || review.deposit.is_some()
            || review.deposit_hash.is_some()
            || native.gas_limit_reserve != p.max_network_fee
        {
            return Err(err(FEE));
        }
        return Ok(Checked {
            policy,
            price: native.effective_gas_price,
            prepared: p,
            fees: Verified {
                transaction_hash: review.transaction_hash.clone(),
                allowance_mode,
                gross_charge: native.execution_fee.clone(),
                execution_fee: native.execution_fee,
                maximum_funding: native.gas_limit_reserve,
                operator_fee: Amount::zero(),
                l1_data_fee: Amount::zero(),
            },
            expired,
        });
    }
    let op = op.ok_or_else(|| err(PREPARATION))?;
    let params = deposit_parameters(review)?;
    let wire = canonical(&review.signed_transaction, MAX_WIRE).ok_or_else(|| err(PREPARATION))?;
    let unsigned_bytes = canonical(unsigned, MAX_WIRE).ok_or_else(|| err(PREPARATION))?;
    let operator = packed::operator_cost(&params, packed::OperatorFeeRule::Jovian, tx.gas_limit)?;
    if op.fee_context_hash != hash(fees)?
        || op.oracle_code_sha256.len() != 64
        || packed::unsigned_fjord_oracle_fee(&params, &unsigned_bytes)? != op.l1_data_fee
        || op.operator_fee != operator.operator_fee_native
        || op.l1_data_fee > op.l1_fee_upper_bound
        || op.execution_reserve != native.gas_limit_reserve
        || p.max_network_fee != op.total_reserve
        || op.total_reserve.0
            != &op.execution_reserve.0 + &op.l1_fee_upper_bound.0 + &op.operator_fee.0
    {
        return Err(err(FEE));
    }
    let cost = cost::fee_only_cost(
        &cost::ExecutionInputs {
            gas_used: review.gas_used,
            gas_limit: tx.gas_limit,
            base_fee: &review.base_fee_per_gas,
            maximum_gas_price: &tx.max_fee_per_gas,
            priority_gas_price: Some(&tx.max_priority_fee_per_gas),
            value: &tx.value,
        },
        cost::RollupInputs::Packed {
            parameters: &params,
            rules: cost::PackedRules::Jovian,
        },
        &wire,
        MAX_WIRE,
    )?;
    if cost.maximum_funding() > &p.max_network_fee || cost.l1_data_fee() > &op.l1_fee_upper_bound {
        return Err(err(FEE));
    }
    Ok(Checked {
        policy,
        price: native.effective_gas_price,
        prepared: p,
        fees: Verified {
            transaction_hash: review.transaction_hash.clone(),
            allowance_mode,
            execution_fee: native.execution_fee,
            l1_data_fee: cost.l1_data_fee().clone(),
            operator_fee: cost.operator_fee().clone(),
            gross_charge: cost.gross_charge().clone(),
            maximum_funding: cost.maximum_funding().clone(),
        },
        expired,
    })
}
