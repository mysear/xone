use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use sha2::{Digest, Sha256};
use xone_domain::{err, hash, Amount, Pool, Result, SnapshotRef};
use xone_routing::Edge;

use crate::{
    address,
    bound_v2::nonzero_address,
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    verify_plan_hash, Context, Plan, Transaction,
};

pub use xone_domain::trident::Executor;

#[derive(Clone, Debug, Serialize)]
pub struct BoundTridentSwap {
    pub transaction: Transaction,
    pub sell_token: String,
    pub executor: Executor,
    pub pool_state_hashes: Vec<String>,
    pub code_dependencies: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub token_implementations: BTreeMap<String, xone_domain::trident::ContractIdentity>,
    pub input: Amount,
    pub min_output: Amount,
    pub quoted_input: Amount,
    pub quoted_output: Amount,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub exact_out: bool,
    pub binding_hash: String,
}

struct SwapAmounts<'a> {
    input_limit: &'a Amount,
    min_output: &'a Amount,
    quoted_input: &'a Amount,
    quoted_output: &'a Amount,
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
    {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        edges,
        executor,
        SwapAmounts {
            input_limit: input,
            min_output: minimum,
            quoted_input: &route.amount_in,
            quoted_output: &route.amount_out,
        },
        false,
    )
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
) -> Result<BoundTridentSwap> {
    exact_out::verify(plan)?;
    if !executor.exact_out {
        return Err(err("TRIDENT_EXACT_OUT_EXECUTOR_REQUIRED"));
    }
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    };
    if route.amount_in != plan.allocation.required_input
        || route.factory != executor.factory.address
        || route.output_target() != &plan.allocation.target_output
        || route.amount_out < plan.allocation.target_output
        || plan.max_sell_amount < route.amount_in
    {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        &route.edges,
        executor,
        SwapAmounts {
            input_limit: &plan.max_sell_amount,
            min_output: &plan.allocation.target_output,
            quoted_input: &route.amount_in,
            quoted_output: &route.amount_out,
        },
        true,
    )
}

#[allow(clippy::too_many_arguments)]
fn bind(
    context: &Context,
    snapshot: &SnapshotRef,
    plan_hash: &str,
    pools: &[Pool],
    edges: &[Edge],
    executor: &Executor,
    amounts: SwapAmounts<'_>,
    exact_out: bool,
) -> Result<BoundTridentSwap> {
    let SwapAmounts {
        input_limit: input,
        min_output: minimum,
        quoted_input,
        quoted_output,
    } = amounts;
    if quoted_input == &Amount::zero()
        || quoted_input > input
        || minimum == &Amount::zero()
        || quoted_output < minimum
        || !(1..=8).contains(&edges.len())
    {
        return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
    }
    validate_evm_scope(snapshot, pools, context)?;
    executor.validate()?;
    let identities = [
        &executor.contract.address,
        &executor.factory.address,
        &executor.master_deployer.address,
        &executor.bento_box.address,
    ];
    for owner in [&context.caller, &context.recipient] {
        nonzero_address(owner)?;
        if identities.contains(&owner) {
            return Err(err("TRIDENT_EXECUTION_OWNER"));
        }
    }
    let deadline = context.deadline_ms / 1000;
    if deadline <= snapshot.block.timestamp_ms / 1000 {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }

    // Both entry points use the same argument layout.
    let mut data = if exact_out {
        vec![0x2c, 0x12, 0xea, 0x13]
    } else {
        vec![0x31, 0x32, 0x6e, 0xda]
    };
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
    let mut token_implementations = BTreeMap::new();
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
        if !executor.matches_pool(pool)
            || edge.protocol != pool.protocol
            || pool.chain_key != context.chain_key
            || state.block_hash != snapshot.block.hash
            || state.timestamp_ms != snapshot.block.timestamp_ms
            || from != current
            || edge.from_token.as_ref().is_some_and(|token| token != from)
            || &edge.to != to
            || !seen.insert(to)
            || pool.pool_id == context.recipient
            || pool.pool_id == context.caller
            || identities.contains(&&pool.pool_id)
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
        for (address, token) in [&pool.token0, &pool.token1].into_iter().zip(&state.tokens) {
            if token_implementations
                .insert(address, token.implementation.as_ref())
                .is_some_and(|previous| previous != token.implementation.as_ref())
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
        sell_token: context.sell_token.clone(),
        pool_state_hashes,
        code_dependencies,
        token_implementations: token_implementations.into_iter().filter_map(|(address, identity)| {
            identity.map(|identity| (address.clone(), identity.clone()))
        }).collect(),
        input: input.clone(),
        min_output: minimum.clone(),
        quoted_input: quoted_input.clone(),
        quoted_output: quoted_output.clone(),
        exact_out,
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&(plan_hash, &bound))?;
    Ok(bound)
}

/// Checks the allowed Solidity runtime builds and their concrete immutable addresses.
pub fn verify_executor_runtime(bound: &BoundTridentSwap, bytes: &[u8]) -> Result<()> {
    if format!("{:x}", Sha256::digest(bytes)) != bound.executor.contract.code_sha256 {
        return Err(err("EVM_RPC_CODE_CHANGED"));
    }
    // solc 0.8.19, optimizer enabled with 200 runs, TridentShareSwap.sol.
    let (expected, offsets): (&str, [&[usize]; 3]) = match bytes.len() {
        5442 if !bound.exact_out => (
            "2dea848b0d7fb42702ec368f80c902bb96eca6d490fb9a0c83ffc46acef7c418",
            [
                &[226, 3573, 4147],
                &[124, 439, 1991, 2141, 2541, 2760, 3166, 3319, 3989],
                &[187, 4315],
            ],
        ),
        6833 if !bound.exact_out => (
            "bee7fbd69166796cb497cd37a5a628c20963485ee81331525434450644ba5bed",
            [
                &[277, 3059, 3633],
                &[
                    175, 395, 718, 1140, 3475, 4471, 4621, 5021, 5240, 5646, 5799,
                ],
                &[238, 3801],
            ],
        ),
        7142 => (
            "6567ed8e5be38ea478d45e3840ba4f36b9609efcab62e77672a93b5344c0f46d",
            [
                &[277, 3361, 3935],
                &[
                    175, 395, 754, 1176, 2118, 3777, 4780, 4930, 5330, 5549, 5955, 6108,
                ],
                &[238, 4103],
            ],
        ),
        _ => return Err(err("TRIDENT_EXECUTOR_RUNTIME")),
    };
    let mut runtime = bytes.to_vec();
    let executor = &bound.executor;
    for (dependency, offsets) in [
        &executor.master_deployer,
        &executor.bento_box,
        &executor.factory,
    ]
    .into_iter()
    .zip(offsets)
    {
        let word = address_word(&dependency.address)?;
        for &offset in offsets {
            let field = &mut runtime[offset..offset + 32];
            if field != word {
                return Err(err("EVM_RPC_CONTRACT_IDENTITY"));
            }
            field.fill(0);
        }
    }
    if format!("{:x}", Sha256::digest(&runtime)) != expected {
        return Err(err("TRIDENT_EXECUTOR_RUNTIME"));
    }
    Ok(())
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
