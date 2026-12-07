//! Binds a standard Uniswap V3 path to the original SwapRouter ABI.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    verify_plan_hash, Context, Plan, Transaction,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, Amount, Pool, Result, SnapshotRef};
use xone_routing::Edge;

pub const PROFILE: &str = "uniswap-v3";
const INIT_CODE_HASH: &str = "e34f199b19b2b4f47f68442619d555527d244f78a3297ea89325f843f87b8b54";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub target: String,
    pub code_sha256: String,
    pub factory: String,
    pub factory_code_sha256: String,
    pub token_code_sha256: BTreeMap<String, String>,
}

impl Executor {
    pub fn validate(&self) -> Result<()> {
        nonzero_address(&self.target)?;
        nonzero_address(&self.factory)?;
        code_hash(&self.code_sha256)?;
        code_hash(&self.factory_code_sha256)?;
        if !(2..=128).contains(&self.token_code_sha256.len()) || self.target == self.factory {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        for (token, digest) in &self.token_code_sha256 {
            nonzero_address(token)?;
            code_hash(digest)?;
        }
        Ok(())
    }

    pub fn supports_pool(&self, pool: &Pool) -> bool {
        pool.protocol == PROFILE
            && pool.token_behavior == "standard"
            && pool.fee_denominator == 1_000_000
            && pool.fee_numerator < pool.fee_denominator
            && pool.pool_id != self.target
            && pool.pool_id != self.factory
            && !self.token_code_sha256.contains_key(&pool.pool_id)
            && pool.v3.as_ref().is_some_and(|state| {
                state.factory == self.factory
                    && state.factory_code_sha256 == self.factory_code_sha256
                    && state.implementation.is_empty()
                    && state.implementation_code_sha256.is_empty()
            })
            && self.token_code_sha256.contains_key(&pool.token0)
            && self.token_code_sha256.contains_key(&pool.token1)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Hop {
    pub pool_id: String,
    pub zero_for_one: bool,
    pub state_hash: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct BoundSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub hops: Vec<Hop>,
    pub code_dependencies: BTreeMap<String, String>,
    pub input_limit: Amount,
    pub min_output: Amount,
    pub quoted_input: Amount,
    pub quoted_output: Amount,
    pub exact_out: bool,
    pub binding_hash: String,
}

struct Amounts<'a> {
    input_limit: &'a Amount,
    min_output: &'a Amount,
    input: &'a Amount,
    output: &'a Amount,
}

pub fn bind_exact_in(plan: &Plan, pools: &[Pool], executor: &Executor) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    };
    if route.amount_in != plan.allocation.sell_amount
        || route.amount_out != plan.allocation.gross_buy_amount
        || plan.allocation.refund != Amount::zero()
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        &route.path.edges,
        executor,
        Amounts {
            input_limit: &route.amount_in,
            min_output: &plan.min_buy_amount,
            input: &route.amount_in,
            output: &route.amount_out,
        },
        false,
    )
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    };
    if route.amount_in != plan.allocation.required_input
        || route.amount_out != plan.allocation.target_output
        || route.output_target() != &plan.allocation.target_output
        || !route.intermediate_surplus.is_empty()
        || !route.intermediate_transfer_fees.is_empty()
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        pools,
        &route.edges,
        executor,
        Amounts {
            input_limit: &plan.max_sell_amount,
            min_output: &route.amount_out,
            input: &route.amount_in,
            output: &route.amount_out,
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
    amounts: Amounts<'_>,
    exact_out: bool,
) -> Result<BoundSwap> {
    executor.validate()?;
    if !context.chain_key.starts_with("evm:")
        || context.chain_key != snapshot.block.chain_key
        || !(1..=8).contains(&edges.len())
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    validate_evm_scope(snapshot, pools, context)?;
    for value in [
        &context.caller,
        &context.recipient,
        &context.sell_token,
        &context.buy_token,
    ] {
        nonzero_address(value).map_err(|_| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
    }
    if context.recipient == executor.target
        || amounts.input.0.bits() > 255
        || amounts.output.0.bits() > 255
        || amounts.input == &Amount::zero()
        || amounts.output == &Amount::zero()
        || amounts.input > amounts.input_limit
        || amounts.output < amounts.min_output
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    let mut current = context.sell_token.as_str();
    let mut tokens = vec![address(current)?];
    let mut fees = Vec::with_capacity(edges.len());
    let mut seen = BTreeSet::new();
    let mut hops = Vec::with_capacity(edges.len());
    let mut code_dependencies = BTreeMap::new();
    for edge in edges {
        let pool = pools
            .iter()
            .find(|pool| pool.pool_id == edge.pool_id)
            .filter(|pool| executor.supports_pool(pool))
            .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
        let state = pool
            .v3
            .as_ref()
            .ok_or_else(|| err("EXECUTION_ADAPTER_UNSUPPORTED"))?;
        let (from, to) = if edge.zero_for_one {
            (&pool.token0, &pool.token1)
        } else {
            (&pool.token1, &pool.token0)
        };
        let fee = pool.fee_numerator as u32;
        if edge.protocol != PROFILE
            || edge.from_token.is_some()
            || edge.orca_two_hop
            || pool.chain_key != context.chain_key
            || current != from
            || edge.to != *to
            || !seen.insert(&pool.pool_id)
            || !matches_pool_address(pool, &executor.factory, fee)?
        {
            return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
        }
        code_hash(&state.code_sha256)?;
        code_dependencies.insert(pool.pool_id.clone(), state.code_sha256.clone());
        for token in [from, to] {
            code_dependencies.insert(token.clone(), executor.token_code_sha256[token].clone());
        }
        hops.push(Hop {
            pool_id: pool.pool_id.clone(),
            zero_for_one: edge.zero_for_one,
            state_hash: hash(pool)?,
        });
        tokens.push(address(to)?);
        fees.push(fee);
        current = to;
    }
    if current != context.buy_token
        || seen.contains(&context.caller)
        || seen.contains(&context.recipient)
    {
        return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
    }
    if exact_out {
        tokens.reverse();
        fees.reverse();
    }
    let mut path = tokens[0].to_vec();
    for (fee, token) in fees.into_iter().zip(tokens.into_iter().skip(1)) {
        path.extend_from_slice(&fee.to_be_bytes()[1..]);
        path.extend_from_slice(&token);
    }
    let mut data = if exact_out {
        [0xf2, 0x8c, 0x04, 0x98]
    } else {
        [0xc0, 0x4b, 0x8d, 0x59]
    }
    .to_vec();
    data.extend_from_slice(&word(32)); // offset to the dynamic tuple
    data.extend_from_slice(&word(160)); // offset to path within the tuple
    data.extend_from_slice(&address_word(address(&context.recipient)?));
    data.extend_from_slice(&word(context.deadline_ms / 1000));
    for n in if exact_out {
        [amounts.min_output, amounts.input_limit]
    } else {
        [amounts.input_limit, amounts.min_output]
    } {
        data.extend_from_slice(&n.to_be_bytes()?);
    }
    data.extend_from_slice(&word(path.len() as u64));
    data.extend_from_slice(&path);
    data.resize(4 + (data.len() - 4).div_ceil(32) * 32, 0);
    let mut swap = BoundSwap {
        transaction: Transaction {
            chain_key: context.chain_key.clone(),
            from: context.caller.clone(),
            to: executor.target.clone(),
            data: format!("0x{}", hex::encode(data)),
            value: Amount::zero(),
        },
        executor: executor.clone(),
        hops,
        code_dependencies,
        input_limit: amounts.input_limit.clone(),
        min_output: amounts.min_output.clone(),
        quoted_input: amounts.input.clone(),
        quoted_output: amounts.output.clone(),
        exact_out,
        binding_hash: String::new(),
    };
    swap.binding_hash = hash(&("uniswap-v3-swap-router/1", plan_hash, snapshot, &swap))?;
    Ok(swap)
}

fn matches_pool_address(pool: &Pool, factory: &str, fee: u32) -> Result<bool> {
    let token0 = address(&pool.token0)?;
    let token1 = address(&pool.token1)?;
    if token0 >= token1 {
        return Ok(false);
    }
    let mut seed = Keccak::v256();
    seed.update(&address_word(token0));
    seed.update(&address_word(token1));
    seed.update(&word(u64::from(fee)));
    let mut salt = [0; 32];
    seed.finalize(&mut salt);
    let mut create = Keccak::v256();
    create.update(&[0xff]);
    create.update(&address(factory)?);
    create.update(&salt);
    create.update(&hex::decode(INIT_CODE_HASH).map_err(|_| err("EXECUTION_ADAPTER_UNSUPPORTED"))?);
    let mut digest = [0; 32];
    create.finalize(&mut digest);
    Ok(digest[12..] == address(&pool.pool_id)?)
}

fn address_word(value: [u8; 20]) -> [u8; 32] {
    let mut word = [0; 32];
    word[12..].copy_from_slice(&value);
    word
}

fn word(value: u64) -> [u8; 32] {
    let mut word = [0; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}
