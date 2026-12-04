use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use xone_domain::{err, hash, trident, Amount, Pool, Result};

use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    verify_plan_hash, Plan, Transaction,
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub contract: trident::ContractIdentity,
    pub factory: trident::ContractIdentity,
    pub master_deployer: trident::ContractIdentity,
    pub bento_box: trident::ContractIdentity,
}

#[derive(Clone, Debug, Serialize)]
pub struct BoundTridentSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub pool_state_hashes: Vec<String>,
    pub code_dependencies: BTreeMap<String, String>,
    pub input: Amount,
    pub min_output: Amount,
    pub binding_hash: String,
}

pub fn bind_exact_in(plan: &Plan, pools: &[Pool], executor: &Executor) -> Result<BoundTridentSwap> {
    verify_plan_hash(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    };
    let input = &plan.allocation.sell_amount;
    let minimum = &plan.min_buy_amount;
    let edges = &route.path.edges;
    if route.amount_in != *input
        || route.amount_out != plan.allocation.gross_buy_amount
        || plan.allocation.refund != Amount::zero()
        || minimum > &route.amount_out
        || input == &Amount::zero()
        || minimum == &Amount::zero()
        || !(1..=8).contains(&edges.len())
    {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    }
    let context = &plan.context;
    let snapshot = &plan.snapshot;
    validate_evm_scope(snapshot, pools, context)?;
    let mut identities = BTreeSet::new();
    for contract in [
        &executor.contract,
        &executor.factory,
        &executor.master_deployer,
        &executor.bento_box,
    ] {
        nonzero_address(&contract.address)?;
        code_hash(&contract.code_sha256)?;
        if !identities.insert(&contract.address) {
            return Err(err("TRIDENT_EXECUTION_IDENTITY"));
        }
    }
    for owner in [&context.caller, &context.recipient] {
        nonzero_address(owner)?;
        if identities.contains(owner) {
            return Err(err("TRIDENT_EXECUTION_OWNER"));
        }
    }
    let deadline = context.deadline_ms / 1000;
    if deadline <= snapshot.block.timestamp_ms / 1000 {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }

    // execute((address,bool)[],address,address,uint256,uint256,address,uint256)
    let mut data = vec![0x31, 0x32, 0x6e, 0xda];
    for field in [
        word(7 * 32),
        address_word(&context.sell_token)?,
        address_word(&context.buy_token)?,
        input.to_be_bytes()?,
        minimum.to_be_bytes()?,
        address_word(&context.recipient)?,
        word(deadline),
        word(edges.len() as u64),
    ] {
        data.extend_from_slice(&field);
    }
    let mut current = &context.sell_token;
    let mut seen = BTreeSet::from([current]);
    let mut pool_state_hashes = Vec::with_capacity(edges.len());
    let mut code_dependencies = BTreeMap::new();
    for edge in edges {
        let pool = pools
            .iter()
            .find(|pool| pool.pool_id == edge.pool_id)
            .ok_or_else(|| err("MISSING_POOL"))?;
        let state = pool
            .trident_constant_product
            .as_ref()
            .ok_or_else(|| err("TRIDENT_EXECUTION_POOL"))?;
        let (from, to) = if edge.zero_for_one {
            (&pool.token0, &pool.token1)
        } else {
            (&pool.token1, &pool.token0)
        };
        if pool.protocol != trident::PROFILE
            || edge.protocol != pool.protocol
            || pool.chain_key != context.chain_key
            || state.block_hash != snapshot.block.hash
            || state.timestamp_ms != snapshot.block.timestamp_ms
            || state.factory != executor.factory
            || state.master_deployer != executor.master_deployer
            || state.bento_box != executor.bento_box
            || from != current
            || edge.from_token.as_ref().is_some_and(|token| token != from)
            || &edge.to != to
            || !seen.insert(to)
            || pool.pool_id == context.recipient
            || pool.pool_id == context.caller
            || identities.contains(&pool.pool_id)
        {
            return Err(err("TRIDENT_EXECUTION_PATH"));
        }
        current = to;
        for (address, digest) in [
            (&pool.pool_id, &state.pool_code_sha256),
            (&pool.token0, &state.tokens[0].token_code_sha256),
            (&pool.token1, &state.tokens[1].token_code_sha256),
        ] {
            if code_dependencies
                .insert(address.clone(), digest.clone())
                .is_some_and(|previous| &previous != digest)
            {
                return Err(err("TRIDENT_EXECUTION_IDENTITY"));
            }
        }
        pool_state_hashes.push(hash(pool)?);
        data.extend_from_slice(&address_word(&pool.pool_id)?);
        data.extend_from_slice(&word(u64::from(state.twap)));
    }
    if current != &context.buy_token {
        return Err(err("TRIDENT_EXECUTION_PATH"));
    }
    let mut bound = BoundTridentSwap {
        transaction: Transaction {
            chain_key: context.chain_key.clone(),
            from: context.caller.clone(),
            to: executor.contract.address.clone(),
            data: format!("0x{}", hex::encode(data)),
            value: Amount::zero(),
        },
        executor: executor.clone(),
        pool_state_hashes,
        code_dependencies,
        input: input.clone(),
        min_output: minimum.clone(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&(&plan.plan_hash, &bound))?;
    Ok(bound)
}

fn address_word(value: &str) -> Result<[u8; 32]> {
    let mut field = [0; 32];
    field[12..].copy_from_slice(&address(value)?);
    Ok(field)
}

fn word(value: u64) -> [u8; 32] {
    let mut field = [0; 32];
    field[24..].copy_from_slice(&value.to_be_bytes());
    field
}
