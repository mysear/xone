pub mod base_v3_split;
pub mod curve_ng;
pub mod direct_v2;
pub mod exact_out;
pub mod lfj_single;
pub mod lfj_v3;
pub mod ordered_v2;
pub mod pancake_v3;
pub mod solana_signed;
pub mod solana_unsigned;
pub mod solana_wsol;
pub mod trident;
pub mod v4_single;
pub mod v3_swap;
pub mod mixed_v2_v3;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use xone_domain::{err, hash, Amount, Result, SnapshotRef};
use xone_optimizer::Allocation;

mod bound_v2_exact_out;
pub use bound_v2_exact_out::{
    bind_v2_exact_out_execution, validate_bound_exact_out_execution, BoundEvmExactOutExecution,
};
mod bound_v2;
pub use bound_v2::{
    bind_v2_execution, validate_bound_execution, BoundEvmExecution, ExecutorIdentity,
};
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Context {
    pub chain_key: String,
    pub caller: String,
    pub recipient: String,
    pub sell_token: String,
    pub buy_token: String,
    pub slippage_bps: u16,
    pub deadline_ms: u64,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub context: Context,
    pub snapshot: SnapshotRef,
    pub allocation: Allocation,
    pub min_buy_amount: Amount,
    pub economic_policy_hash: String,
    pub plan_hash: String,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Transaction {
    pub chain_key: String,
    pub from: String,
    pub to: String,
    pub data: String,
    pub value: Amount,
}
pub fn build(
    context: &Context,
    allocation: &Allocation,
    snapshot: &SnapshotRef,
    policy: &str,
) -> Result<Plan> {
    let minimum = validate_plan(context, allocation, snapshot)?;
    validate_policy(policy)?;
    let hash = hash(
        &serde_json::json!({"context":context,"snapshot":snapshot,"allocation":allocation,"min_buy_amount":minimum,"economic_policy_hash":policy}),
    )?;
    Ok(Plan {
        context: context.clone(),
        snapshot: snapshot.clone(),
        allocation: allocation.clone(),
        min_buy_amount: minimum,
        economic_policy_hash: policy.into(),
        plan_hash: hash,
    })
}

fn validate_policy(policy: &str) -> Result<()> {
    if policy.trim().is_empty() {
        return Err(err("INVALID_ECONOMIC_POLICY"));
    }
    Ok(())
}

// Historical quote contexts can still be committed. Encoding a call must
// reject a deadline already expired at the referenced state.
fn validate_evm_deadline(context: &Context, snapshot: &SnapshotRef) -> Result<()> {
    if context.deadline_ms <= snapshot.block.timestamp_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    Ok(())
}

/// Check an allocation against the same rules used to make its commitment.
pub fn validate_candidate(context: &Context, allocation: &Allocation, snapshot: &SnapshotRef) -> Result<()> {
    validate_plan(context, allocation, snapshot).map(|_| ())
}

fn validate_plan(context: &Context, allocation: &Allocation, snapshot: &SnapshotRef) -> Result<Amount> {
    if context.chain_key != snapshot.block.chain_key
        || context.caller.trim().is_empty()
        || context.recipient.trim().is_empty()
        || context.sell_token == context.buy_token
        || context.slippage_bps > 10000
    {
        return Err(err("INVALID_EXECUTION_CONTEXT"));
    }
    let solana = context.chain_key.starts_with("solana:");
    let requested = &allocation.sell_amount.0 + &allocation.refund.0;
    if solana && (requested.bits() > 64 || allocation.gross_buy_amount.0.bits() > 64) {
        return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
    }
    if requested.bits() > 256 || allocation.gross_buy_amount.0.bits() > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    let consumed: BigUint = allocation
        .routes
        .iter()
        .map(|route| &route.amount_in.0)
        .sum();
    let delivered: BigUint = allocation
        .routes
        .iter()
        .map(|route| &route.amount_out.0)
        .sum();
    if allocation.routes.is_empty()
        || consumed != allocation.sell_amount.0
        || delivered != allocation.gross_buy_amount.0
        || allocation.net_buy_amount > allocation.gross_buy_amount
        || allocation.routes.iter().any(|route| {
            route.amount_in == Amount::zero()
                || route.amount_out == Amount::zero()
                || route.path.amount_in != route.amount_in
                || route.path.amount_out != route.amount_out
        })
    {
        return Err(err("EXACT_IN_INVALID_ALLOCATION"));
    }
    for route in &allocation.routes {
        let path = &route.path;
        xone_routing::validate_orca_two_hop_edges(&path.edges)?;
        if !solana && path.edges.iter().any(|edge| edge.orca_two_hop) {
            return Err(err("ORCA_TWO_HOP_PATH"));
        }
        let mut pools = BTreeSet::new();
        let mut tokens = BTreeSet::new();
        if path.edges.is_empty()
            || path.tokens.len() != path.edges.len() + 1
            || path.tokens.first() != Some(&context.sell_token)
            || path.tokens.last() != Some(&context.buy_token)
            || !path.tokens.iter().all(|token| !token.trim().is_empty() && tokens.insert(token))
            || !path
                .edges
                .iter()
                .zip(path.tokens.windows(2))
                .all(|(edge, pair)| {
                    !edge.pool_id.trim().is_empty()
                        && !edge.protocol.trim().is_empty()
                        && pools.insert(&edge.pool_id)
                        && edge.to == pair[1]
                        && edge.from_token.as_ref().is_none_or(|from| from == &pair[0])
                })
        {
            return Err(err("EXACT_IN_INVALID_ALLOCATION_PATH"));
        }
    }
    let mut minimum = minimum_output(&allocation.gross_buy_amount, context.slippage_bps)?;
    if let [route] = allocation.routes.as_slice() {
        let signed_deltas = xone_routing::uses_singleton_signed_execution(&route.path.edges);
        if signed_deltas {
            xone_routing::validate_singleton_execution_amount(&allocation.sell_amount)?;
            xone_routing::validate_singleton_execution_amount(&allocation.gross_buy_amount)?;
        }
        if signed_deltas
            || matches!(route.path.edges.as_slice(), [edge] if edge.protocol == curve_ng::PROFILE)
            || route
                .path
                .edges
                .first()
                .is_some_and(|edge| edge.protocol == xone_domain::trident::PROFILE)
        {
            // A zero minimum produced by rounding is invalid for this executor.
            minimum = minimum.max(Amount::checked(1u8.into())?);
        }
    }
    Ok(minimum)
}
fn minimum_output(gross: &Amount, slippage_bps: u16) -> Result<Amount> {
    Amount::checked(&gross.0 * BigUint::from(10000 - slippage_bps) / BigUint::from(10000u64))
}
/// Recompute the original economic commitment and exact slippage floor.
/// This intentionally accepts generic quote contexts; EVM validation belongs to binding.
pub fn verify_plan_hash(plan: &Plan) -> Result<()> {
    let expected = build(
        &plan.context,
        &plan.allocation,
        &plan.snapshot,
        &plan.economic_policy_hash,
    )?;
    if plan.min_buy_amount != expected.min_buy_amount || plan.plan_hash != expected.plan_hash {
        return Err(err("PLAN_HASH_MISMATCH"));
    }
    Ok(())
}

fn address(s: &str) -> Result<[u8; 20]> {
    let b = hex::decode(
        s.strip_prefix("0x")
            .ok_or_else(|| err("INVALID_EVM_ADDRESS"))?,
    )
    .map_err(|_| err("INVALID_EVM_ADDRESS"))?;
    b.try_into().map_err(|_| err("INVALID_EVM_ADDRESS"))
}

fn v2_address(value: &str) -> Result<[u8; 20]> {
    let bytes = address(value)?;
    if bytes == [0; 20] {
        return Err(err("ZERO_EVM_ADDRESS"));
    }
    Ok(bytes)
}

fn word(v: &BigUint) -> Result<[u8; 32]> {
    Amount::checked(v.clone())?.to_be_bytes()
}
/// Build a standard V2 router call only for a single fully ordered route.
/// Split routes require a separately audited batch executor and are rejected here.
pub fn evm_transaction(plan: &Plan, target: &str, allowlist: &[String]) -> Result<Transaction> {
    verify_plan_hash(plan)?;
    if !allowlist.iter().any(|v| v.eq_ignore_ascii_case(target)) {
        return Err(err("EXECUTION_TARGET_NOT_ALLOWED"));
    }
    if !plan.context.chain_key.starts_with("evm:")
        || plan.allocation.routes.len() != 1
        || plan.allocation.refund != Amount::zero()
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    let route = &plan.allocation.routes[0];
    let legacy =
        !route.path.edges.is_empty() && route.path.edges.iter().all(|e| e.protocol == "uniswap-v2");
    let complete = !route.path.edges.is_empty()
        && route
            .path
            .edges
            .iter()
            .all(|edge| edge.protocol == xone_domain::v2_swap::PROFILE);
    if route.path.edges.len() > 8 || route.path.tokens.len() != route.path.edges.len() + 1 {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    if !(legacy || complete) {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    xone_domain::validate_chain(&plan.context.chain_key)?;
    validate_evm_deadline(&plan.context, &plan.snapshot)?;
    v2_address(target)?;
    v2_address(&plan.context.caller)?;
    let recipient = v2_address(&plan.context.recipient)?;
    let mut data = vec![0x38, 0xed, 0x17, 0x39];
    data.extend(word(&route.amount_in.0)?);
    data.extend(word(&plan.min_buy_amount.0)?);
    data.extend(word(&BigUint::from(160u64))?);
    data.extend([0u8; 12]);
    data.extend(recipient);
    data.extend(word(&BigUint::from(plan.context.deadline_ms / 1000))?);
    data.extend(word(&BigUint::from(route.path.tokens.len()))?);
    for token in &route.path.tokens {
        data.extend([0u8; 12]);
        data.extend(v2_address(token)?);
    }
    Ok(Transaction {
        chain_key: plan.context.chain_key.clone(),
        from: plan.context.caller.clone(),
        to: target.into(),
        data: format!("0x{}", hex::encode(data)),
        value: Amount::zero(),
    })
}
