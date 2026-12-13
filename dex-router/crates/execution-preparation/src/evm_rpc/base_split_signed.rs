//! Conditional Jovian accounting using one RPC's observed L1-info deposit.
//! Deposit consistency does not establish fork activation or block inclusion.
use super::{
    base_split_rpc, data, uint64, BaseSplitFeeEstimate, BaseSplitFees, BaseSplitObservation, Rpc,
};
use crate::{evm, op_chain_cost as cost, op_packed_cost as packed};
use serde::Serialize;
use serde_json::{json, Value};
use std::time::Instant;
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, Amount, Result, SnapshotRef};
use xone_execution_plan::base_v3_split::BoundSwap;

const DEPOSITOR: &str = "0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001";
const L1_BLOCK: &str = "0x4200000000000000000000000000000000000015";
const INVALID: &str = "BASE_V3_SPLIT_DEPOSIT_MISMATCH";
const MAX_SIGNED_BYTES: usize = 1024;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BaseSplitSignedFees {
    pub cost: cost::ChainCost,
    pub native_balance_covers_maximum: bool,
    pub deposit_hash: String,
}

/// Caller authenticates the signed type-2 transaction and matches the returned
/// unsigned envelope to its signing payload before using this estimate.
/// The signed bytes are only used locally for the compression calculation.
pub async fn estimate_signed_base_v3_split(
    url: &str,
    genesis_hash: &str,
    snapshot: &SnapshotRef,
    bound: &BoundSwap,
    quoted_input: &Amount,
    quoted_output: &Amount,
    fees: &BaseSplitFees,
    signed_wire: &[u8],
    deadline: Instant,
) -> Result<BaseSplitObservation> {
    if signed_wire.first() != Some(&2) || signed_wire.len() > MAX_SIGNED_BYTES {
        return Err(err("BASE_V3_SPLIT_SIGNED_WIRE"));
    }
    base_split_rpc(
        url,
        genesis_hash,
        snapshot,
        bound,
        Some((quoted_input, quoted_output)),
        Some((fees, Some(signed_wire))),
        deadline,
    )
    .await
}

fn keccak(value: &[u8]) -> [u8; 32] {
    let mut hash = Keccak::v256();
    hash.update(value);
    let mut out = [0; 32];
    hash.finalize(&mut out);
    out
}

// Match the canonical Regolith L1-info deposit, including domain 1 source
// binding. RPC-provided nonce and block identity do not enter this RLP.
fn deposit_wire(input: &[u8]) -> Result<([u8; 32], Vec<u8>)> {
    let mut origin = [0; 64];
    origin[..32].copy_from_slice(&input[100..132]);
    origin[56..].copy_from_slice(&input[12..20]);
    let mut domain = [0; 64];
    domain[31] = 1;
    domain[32..].copy_from_slice(&keccak(&origin));
    let source = keccak(&domain);
    let mut fields = evm::rlp_string(&source);
    for address in [DEPOSITOR, L1_BLOCK] {
        fields.extend(evm::rlp_string(&data(&json!(address), Some(20))?));
    }
    // No mint or value, 1,000,000 gas, non-system deposit.
    for field in [&[][..], &[], &[0x0f, 0x42, 0x40], &[], input] {
        fields.extend(evm::rlp_string(field));
    }
    let mut wire = vec![0x7e];
    wire.extend(evm::rlp_length(fields.len(), 0xc0, 0xf7));
    wire.extend(fields);
    Ok((source, wire))
}

fn parameters(input: &[u8], block_time: u64) -> Result<packed::PackedParameters> {
    let attributes = packed::decode_packed_attributes(input)?;
    let timestamp = u64::from_be_bytes(input[20..28].try_into().unwrap());
    if input.len() != 178
        || timestamp == 0
        || timestamp > block_time
        || input[28..36] == [0; 8]
        || input[100..132] == [0; 32]
        || input[132..144] != [0; 12]
    {
        return Err(err(INVALID));
    }
    Ok(attributes)
}

/// The caller verifies inclusion at index zero. Re-encoding from only the
/// fixed-size final field checks the entire typed RLP, including sourceHash.
pub fn base_split_deposit_parameters(
    wire: &[u8],
    block_time: u64,
) -> Result<packed::PackedParameters> {
    let input = &wire[wire.len().saturating_sub(178)..];
    let attributes = parameters(input, block_time)?;
    if deposit_wire(input)?.1 != wire {
        return Err(err(INVALID));
    }
    Ok(attributes)
}

pub(super) async fn reconcile(
    rpc: &mut Rpc,
    snapshot: &SnapshotRef,
    header: &Value,
    fees: &BaseSplitFeeEstimate,
    signed_wire: &[u8],
) -> Result<BaseSplitSignedFees> {
    let block = &snapshot.block;
    let tx = rpc
        .call(
            "eth_getTransactionByBlockHashAndIndex",
            json!([block.hash, "0x0"]),
        )
        .await?;
    if tx["blockHash"] != block.hash
        || uint64(&tx["blockNumber"])? != block.number_or_slot
        || tx["transactionIndex"] != "0x0"
        || tx["type"] != "0x7e"
        || tx["from"] != DEPOSITOR
        || tx["to"] != L1_BLOCK
        || tx["gas"] != "0xf4240"
        || tx["value"] != "0x0"
        || (!tx["mint"].is_null() && tx["mint"] != "0x0")
        || (!tx["isSystemTx"].is_null() && tx["isSystemTx"] != false)
    {
        return Err(err(INVALID));
    }
    let input = data(&tx["input"], Some(178))?;
    let parameters = parameters(&input, block.timestamp_ms / 1000)?;
    let (source, wire) = deposit_wire(&input)?;
    let deposit_hash = format!("0x{}", hex::encode(keccak(&wire)));
    if tx["sourceHash"] != format!("0x{}", hex::encode(source))
        || tx["hash"] != deposit_hash
        || header["transactions"][0] != deposit_hash
    {
        return Err(err(INVALID));
    }
    let unsigned = hex::decode(&fees.unsigned_transaction[2..]).map_err(|_| err(INVALID))?;
    if packed::unsigned_fjord_oracle_fee(&parameters, &unsigned)? != fees.l1_data_fee
        || packed::operator_cost(&parameters, packed::OperatorFeeRule::Jovian, fees.gas_units)?
            .operator_fee_native
            != fees.operator_fee
    {
        return Err(err("BASE_V3_SPLIT_ORACLE_MISMATCH"));
    }
    let cost = cost::fee_only_cost(
        &cost::ExecutionInputs {
            gas_used: fees.gas_units,
            gas_limit: fees.gas_limit,
            base_fee: &fees.base_fee_per_gas,
            maximum_gas_price: &fees.max_fee_per_gas,
            priority_gas_price: Some(&fees.max_priority_fee_per_gas),
            value: &Amount::zero(),
        },
        cost::RollupInputs::Packed {
            parameters: &parameters,
            rules: cost::PackedRules::Jovian,
        },
        signed_wire,
        MAX_SIGNED_BYTES,
    )?;
    Ok(BaseSplitSignedFees {
        native_balance_covers_maximum: &fees.native_balance >= cost.maximum_funding(),
        cost,
        deposit_hash,
    })
}
