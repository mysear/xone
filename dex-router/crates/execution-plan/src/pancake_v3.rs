//! Single-pool ERC-20 execution through the deployed BSC V3-only SwapRouter.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    verify_plan_hash, Context, ExecutorIdentity, Plan, Transaction,
};
use serde::Serialize;
use std::collections::BTreeMap;
use xone_domain::{
    err, hash,
    v3::{PANCAKE_V3_BSC_FACTORY, PANCAKE_V3_BSC_FACTORY_SHA256},
    Amount, Pool, Result, SnapshotRef,
};
use xone_routing::Edge;

pub const CHAIN: &str = "evm:56";
pub const PROFILE: &str = "pancake-v3";
pub const GENESIS: &str = "0x0d21840abff46b96c84b2ac9e10e4f5cdaeb5693cb665db62a2f3b02d2d57b5b";
pub const ROUTER: &str = "0x1b81d678ffb9c0263b24a97847620c99d213eb14";
pub const ROUTER_CODE_SHA256: &str =
    "4697892c533f4b891875765d28fc24cfccf579834f41644c139e7a4986a08566";
pub const DEPLOYER: &str = "0x41ff9aa7e16b8b1a8a8dc4f0efacd93d02d071c9";
pub const WBNB: &str = "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c";
const INIT_CODE_HASH: &str = "6ce8eb472fa82df5469c6ab6d485f17c3ad13c8cd7af59b3d4a8026c5ce0f7e2";

pub fn executor() -> ExecutorIdentity {
    ExecutorIdentity {
        target: ROUTER.into(),
        code_sha256: ROUTER_CODE_SHA256.into(),
        factory: PANCAKE_V3_BSC_FACTORY.into(),
        factory_code_sha256: PANCAKE_V3_BSC_FACTORY_SHA256.into(),
        adapter_version: "pancake-v3/bsc-official-swap-router-single-1".into(),
    }
}

pub fn supports_pool(pool: &Pool, token_code_sha256: &BTreeMap<String, String>) -> bool {
    pool.chain_key == CHAIN
        && pool.protocol == PROFILE
        && pool.token_behavior == "standard"
        && pool.fee_denominator == 1_000_000
        && pool.fee_numerator < pool.fee_denominator
        && pool.v3.as_ref().is_some_and(|state| {
            state.factory == PANCAKE_V3_BSC_FACTORY
                && state.factory_code_sha256 == PANCAKE_V3_BSC_FACTORY_SHA256
                && state.implementation.is_empty()
                && state.implementation_code_sha256.is_empty()
                && state.swap_fees.is_some()
                && state.oracle.is_some()
        })
        && [&pool.token0, &pool.token1].into_iter().all(|token| {
            ![ROUTER, DEPLOYER, PANCAKE_V3_BSC_FACTORY, &pool.pool_id].contains(&token.as_str())
                && token_code_sha256
                    .get(token)
                    .is_some_and(|digest| code_hash(digest).is_ok())
        })
}

#[derive(Debug, Serialize)]
pub struct BoundSwap<'a> {
    context: &'a Context,
    snapshot: &'a SnapshotRef,
    plan_hash: &'a str,
    pool: &'a Pool,
    transaction: Transaction,
    executor: ExecutorIdentity,
    token_code_sha256: BTreeMap<String, String>,
    required_input: &'a Amount,
    quoted_result: &'a Amount,
    exact_out: bool,
    binding_hash: String,
}

impl<'a> BoundSwap<'a> {
    pub fn context(&self) -> &Context {
        self.context
    }
    pub fn snapshot(&self) -> &SnapshotRef {
        self.snapshot
    }
    pub fn plan_hash(&self) -> &str {
        self.plan_hash
    }
    pub fn pool(&self) -> &Pool {
        self.pool
    }
    pub fn transaction(&self) -> &Transaction {
        &self.transaction
    }
    pub fn executor(&self) -> &ExecutorIdentity {
        &self.executor
    }
    pub fn token_code_sha256(&self) -> &BTreeMap<String, String> {
        &self.token_code_sha256
    }
    pub fn required_input(&self) -> &Amount {
        self.required_input
    }
    pub fn quoted_result(&self) -> &Amount {
        self.quoted_result
    }
    pub fn exact_out(&self) -> bool {
        self.exact_out
    }
    pub fn binding_hash(&self) -> &str {
        &self.binding_hash
    }
    // The RPC adapter still verifies the full pool. Consumers can rebuild
    // this commitment from the anchored pool digest without its tick ledger.
    pub fn public_binding(&self) -> Result<serde_json::Value> {
        Ok(serde_json::json!({
            "context":self.context, "snapshot":self.snapshot, "plan_hash":self.plan_hash,
            "pool_state_hash":hash(self.pool)?, "executor":self.executor,
            "transaction":self.transaction, "token_code_sha256":self.token_code_sha256,
            "required_input":self.required_input, "quoted_result":self.quoted_result,
            "exact_out":self.exact_out, "binding_hash":self.binding_hash
        }))
    }
}

pub fn bind_exact_in<'a>(
    plan: &'a Plan,
    pools: &'a [Pool],
    token_code_sha256: &BTreeMap<String, String>,
) -> Result<BoundSwap<'a>> {
    verify_plan_hash(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(unsupported());
    };
    let [edge] = route.path.edges.as_slice() else {
        return Err(unsupported());
    };
    if plan.allocation.refund != Amount::zero()
        || route.amount_in != plan.allocation.sell_amount
        || route.amount_out != plan.allocation.gross_buy_amount
    {
        return Err(unsupported());
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        edge,
        pools,
        token_code_sha256,
        &plan.allocation.sell_amount,
        &plan.min_buy_amount,
        &route.amount_out,
        false,
    )
}

pub fn bind_exact_out<'a>(
    plan: &'a ExactOutPlan,
    pools: &'a [Pool],
    token_code_sha256: &BTreeMap<String, String>,
) -> Result<BoundSwap<'a>> {
    exact_out::verify(plan)?;
    let [route] = plan.allocation.routes.as_slice() else {
        return Err(unsupported());
    };
    let [edge] = route.edges.as_slice() else {
        return Err(unsupported());
    };
    if route.output_target() != &plan.allocation.target_output
        || route.amount_out != plan.allocation.target_output
        || route.amount_in != plan.allocation.required_input
        || plan.allocation.gross_output() != &route.amount_out
        || !route.intermediate_surplus.is_empty()
        || !route.intermediate_transfer_fees.is_empty()
    {
        return Err(unsupported());
    }
    bind(
        &plan.context,
        &plan.snapshot,
        &plan.plan_hash,
        edge,
        pools,
        token_code_sha256,
        &plan.max_sell_amount,
        &plan.allocation.target_output,
        &route.amount_in,
        true,
    )
}

fn unsupported() -> xone_domain::Error {
    err("EXECUTION_ADAPTER_UNSUPPORTED")
}

#[allow(clippy::too_many_arguments)]
fn bind<'a>(
    context: &'a Context,
    snapshot: &'a SnapshotRef,
    plan_hash: &'a str,
    edge: &Edge,
    pools: &'a [Pool],
    token_code_sha256: &BTreeMap<String, String>,
    input_limit: &'a Amount,
    min_output: &Amount,
    quoted_result: &'a Amount,
    exact_out: bool,
) -> Result<BoundSwap<'a>> {
    if context.chain_key != CHAIN
        || snapshot.block.chain_key != CHAIN
        || edge.protocol != PROFILE
        || edge.from_token.is_some()
        || edge.orca_two_hop
        || edge.to != context.buy_token
        || input_limit.0.bits() > 255
        || min_output.0.bits() > 255
        || quoted_result.0.bits() > 255
        || input_limit == &Amount::zero()
        || min_output == &Amount::zero()
        || quoted_result == &Amount::zero()
    {
        return Err(unsupported());
    }
    validate_evm_scope(snapshot, pools, context)?;
    let pool = pools
        .iter()
        .find(|pool| pool.pool_id == edge.pool_id)
        .filter(|pool| supports_pool(pool, token_code_sha256))
        .ok_or_else(unsupported)?;
    let (sell, buy) = if edge.zero_for_one {
        (&pool.token0, &pool.token1)
    } else {
        (&pool.token1, &pool.token0)
    };
    if &context.sell_token != sell || &context.buy_token != buy {
        return Err(unsupported());
    }
    let fee = pool.fee_numerator as u32;
    if !crate::v3_swap::matches_pool_address_from(pool, DEPLOYER, fee, INIT_CODE_HASH)? {
        return Err(unsupported());
    }
    for party in [&context.caller, &context.recipient] {
        nonzero_address(party)?;
        if [
            ROUTER,
            DEPLOYER,
            PANCAKE_V3_BSC_FACTORY,
            &pool.pool_id,
            sell,
            buy,
        ]
        .contains(&party.as_str())
        {
            return Err(err("EXECUTION_FUNDS_CONTEXT"));
        }
    }
    let calldata = encode_single(context, fee, input_limit, min_output, exact_out)?;
    let mut bound = BoundSwap {
        context,
        snapshot,
        plan_hash,
        pool,
        executor: executor(),
        required_input: input_limit,
        token_code_sha256: [sell, buy]
            .into_iter()
            .map(|token| (token.clone(), token_code_sha256[token].clone()))
            .collect(),
        quoted_result,
        exact_out,
        binding_hash: String::new(),
        transaction: Transaction {
            chain_key: CHAIN.into(),
            from: context.caller.clone(),
            to: ROUTER.into(),
            data: format!("0x{}", hex::encode(calldata)),
            value: Amount::zero(),
        },
    };
    bound.binding_hash = hash(&bound.public_binding()?)?;
    Ok(bound)
}

fn address_word(value: &str) -> Result<[u8; 32]> {
    let mut word = [0u8; 32];
    word[12..].copy_from_slice(&address(value)?);
    Ok(word)
}

fn encode_single(
    context: &Context,
    fee: u32,
    input_limit: &Amount,
    min_output: &Amount,
    exact_out: bool,
) -> Result<Vec<u8>> {
    let mut data = if exact_out {
        [0xdb, 0x3e, 0x21, 0x98].to_vec()
    } else {
        [0x41, 0x4b, 0xf3, 0x89].to_vec()
    };
    data.extend(address_word(&context.sell_token)?);
    data.extend(address_word(&context.buy_token)?);
    let mut fee_word = [0u8; 32];
    fee_word[28..].copy_from_slice(&fee.to_be_bytes());
    data.extend(fee_word);
    data.extend(address_word(&context.recipient)?);
    let mut deadline = [0u8; 32];
    deadline[24..].copy_from_slice(&(context.deadline_ms / 1000).to_be_bytes());
    data.extend(deadline);
    for amount in if exact_out {
        [min_output, input_limit]
    } else {
        [input_limit, min_output]
    } {
        data.extend(amount.to_be_bytes()?);
    }
    data.extend([0u8; 32]);
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pinned_router_encodes_the_recipient_deadline_and_directional_limits() {
        let context = Context {
            chain_key: CHAIN.into(),
            caller: format!("0x{}", "aa".repeat(20)),
            sell_token: format!("0x{}", "11".repeat(20)),
            buy_token: format!("0x{}", "22".repeat(20)),
            recipient: format!("0x{}", "33".repeat(20)),
            deadline_ms: 2_123_456,
            slippage_bps: 100,
        };
        for exact_out in [false, true] {
            let data = encode_single(
                &context,
                500,
                &"600".parse().unwrap(),
                &"191".parse().unwrap(),
                exact_out,
            )
            .unwrap();
            assert_eq!(data.len(), 260);
            assert_eq!(
                hex::encode(&data[..4]),
                if exact_out { "db3e2198" } else { "414bf389" }
            );
            assert_eq!(&data[16..36], &[0x11; 20]);
            assert_eq!(&data[48..68], &[0x22; 20]);
            assert_eq!(&data[98..100], &500u16.to_be_bytes());
            assert_eq!(&data[112..132], &[0x33; 20]);
            assert_eq!(&data[156..164], &2123u64.to_be_bytes());
            let (fifth, sixth) = if exact_out {
                (191u16, 600u16)
            } else {
                (600u16, 191u16)
            };
            assert_eq!(&data[194..196], &fifth.to_be_bytes());
            assert_eq!(&data[226..228], &sixth.to_be_bytes());
            assert_eq!(&data[228..260], &[0; 32]);
        }
    }
}
