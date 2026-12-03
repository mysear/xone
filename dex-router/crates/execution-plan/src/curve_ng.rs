use super::{address, bound_v2_exact_out::validate_evm_scope, verify_plan_hash, Plan, Transaction};
use serde::Serialize;
use xone_domain::{
    curve_ng_state::ERC4626_ADAPTER, err, hash, singleton::ZERO_ADDRESS, Amount, Pool, Result,
};

pub const PROFILE: &str = "curve-stableswap-ng";

pub fn supports(pool: &Pool) -> bool {
    pool.protocol == PROFILE
        && pool.token_behavior == "standard"
        && matches!(
            pool.adapter_version.as_str(),
            "curve-stableswap-ng/3332cd44-standard-1" | ERC4626_ADAPTER
        )
}

#[derive(Serialize)]
pub struct BoundSwap {
    pub plan_hash: String,
    pub pool: String,
    pub pool_code_sha256: String,
    pub sell_index: usize,
    pub buy_index: usize,
    pub input: Amount,
    pub minimum_received: Amount,
    pub transaction: Transaction,
}

impl BoundSwap {
    pub fn binding_hash(&self) -> Result<String> {
        hash(&self)
    }
}

pub fn bind(plan: &Plan, pools: &[Pool], executor: &str) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    };
    let [edge] = route.path.edges.as_slice() else {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    };
    let pool = pools
        .iter()
        .find(|pool| pool.pool_id == edge.pool_id && supports(pool))
        .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
    let context = &plan.context;
    let block = &plan.snapshot.block;
    validate_evm_scope(&plan.snapshot, pools, context)?;
    let state = pool
        .multi_asset
        .as_ref()
        .ok_or_else(|| err("CURVE_NG_EXECUTION_POOL"))?;
    let ng = state
        .curve_ng
        .as_ref()
        .ok_or_else(|| err("CURVE_NG_EXECUTION_POOL"))?;
    let deadline = context.deadline_ms / 1000;
    if ng.block_hash != block.hash
        || ng.block_number != block.number_or_slot
        || ng.timestamp.checked_mul(1000) != Some(block.timestamp_ms)
        || edge.protocol != pool.protocol
        || edge.from_token.as_ref() != Some(&context.sell_token)
        || edge.to != context.buy_token
        || deadline <= ng.timestamp
        || route.amount_in != plan.allocation.sell_amount
        || route.amount_out != plan.allocation.gross_buy_amount
        || plan.allocation.refund != Amount::zero()
        || route.amount_in == Amount::zero()
        || plan.min_buy_amount == Amount::zero()
    {
        return Err(err("CURVE_NG_EXECUTION_BINDING"));
    }
    for account in [executor, &context.caller, &context.recipient] {
        xone_domain::protocols::validate_address(account)?;
        if account == ZERO_ADDRESS || account == pool.pool_id {
            return Err(err("CURVE_NG_EXECUTION_ACCOUNT"));
        }
    }
    if context.recipient == executor || context.caller == executor {
        return Err(err("CURVE_NG_EXECUTION_ACCOUNT"));
    }
    let replay = xone_optimizer::evaluate_allocation_with_funds(
        pools,
        std::slice::from_ref(route),
        &Amount::zero(),
        xone_routing::Funds {
            sender: &context.caller,
            recipient: &context.recipient,
        },
    )?;
    if replay.gross_buy_amount != plan.allocation.gross_buy_amount {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    let index = |token| {
        state
            .assets
            .iter()
            .position(|asset| &asset.token == token)
            .ok_or_else(|| err("CURVE_NG_EXECUTION_BINDING"))
    };
    let sell_index = index(&context.sell_token)?;
    let buy_index = index(&context.buy_token)?;
    let recipient = hex::encode(address(&context.recipient)?);
    // execute(uint256,uint256,uint256,uint256,address,uint256)
    let data = format!(
        "0x090af877{sell_index:064x}{buy_index:064x}{}{}{recipient:0>64}{deadline:064x}",
        hex::encode(route.amount_in.to_be_bytes()?),
        hex::encode(plan.min_buy_amount.to_be_bytes()?)
    );
    Ok(BoundSwap {
        plan_hash: plan.plan_hash.clone(),
        pool: pool.pool_id.clone(),
        pool_code_sha256: state.code_sha256.clone(),
        sell_index,
        buy_index,
        input: route.amount_in.clone(),
        minimum_received: plan.min_buy_amount.clone(),
        transaction: Transaction {
            chain_key: context.chain_key.clone(),
            from: context.caller.clone(),
            to: executor.into(),
            data,
            value: Amount::zero(),
        },
    })
}
