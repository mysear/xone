//! Unsigned BaseV3Split calls for the pinned WETH/USDC deployments.
//! The executor identity comes from trusted configuration. Before signing,
//! independently check deployed code, allowance and the current chain state.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out::{self, ExactOutPlan},
    verify_plan_hash, word, Context, Plan, Transaction,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, slipstream_context, Amount, Pool, Result, SnapshotRef};
use xone_routing::{exact_out as reverse, Funds};

const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const UNSUPPORTED: &str = "EXECUTION_ADAPTER_UNSUPPORTED";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub target: String,
    pub code_sha256: String,
}

#[derive(Debug, Serialize)]
pub struct Allowance {
    pub token: String,
    pub owner: String,
    pub spender: String,
    pub amount: Amount,
}

#[derive(Debug, Serialize)]
pub struct BoundSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub allowance: Allowance,
    pub pool_state_hashes: BTreeMap<String, String>,
    pub min_output: Amount,
    pub max_input: Amount,
    pub exact_out: bool,
    pub plan_hash: String,
    pub binding_hash: String,
}

pub fn bind_exact_in(
    plan: &Plan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    let allocation = &plan.allocation;
    if allocation.refund != Amount::zero() || allocation.routes.len() != 2 {
        return Err(err(UNSUPPORTED));
    }
    let mut state = state(pools)?;
    let legs = [&allocation.routes[0], &allocation.routes[1]];
    let bound = bind(
        &plan.context,
        &plan.snapshot,
        pools,
        &state,
        executor,
        now_ms,
        &plan.plan_hash,
        false,
        &allocation.sell_amount,
        &plan.min_buy_amount,
        legs.map(|leg| (&leg.path.edges[..], &leg.amount_in, &leg.amount_out)),
    )?;
    for leg in legs {
        if xone_routing::evaluate_path_with_funds(
            &mut state,
            &leg.path.edges,
            &leg.amount_in,
            funds(&plan.context),
        )? != leg.amount_out
        {
            return Err(err("EXECUTION_QUOTE_MISMATCH"));
        }
    }
    Ok(bound)
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    let allocation = &plan.allocation;
    if allocation.routes.len() != 2 || allocation.gross_output() != &allocation.target_output {
        return Err(err(UNSUPPORTED));
    }
    let mut state = state(pools)?;
    let legs = [&allocation.routes[0], &allocation.routes[1]];
    let bound = bind(
        &plan.context,
        &plan.snapshot,
        pools,
        &state,
        executor,
        now_ms,
        &plan.plan_hash,
        true,
        &plan.max_sell_amount,
        &plan.min_buy_amount,
        legs.map(|leg| (&leg.edges[..], &leg.amount_in, &leg.amount_out)),
    )?;
    for leg in legs {
        let expected = reverse::evaluate_path(
            &mut state,
            &leg.edges,
            &leg.amount_out,
            funds(&plan.context),
        )?;
        if hash(leg)? != hash(&expected)? {
            return Err(err("EXECUTION_QUOTE_MISMATCH"));
        }
    }
    Ok(bound)
}

fn funds(ctx: &Context) -> Funds<'_> {
    Funds {
        sender: &ctx.caller,
        recipient: &ctx.recipient,
    }
}

fn state(pools: &[Pool]) -> Result<BTreeMap<String, Pool>> {
    if pools.len() != 2 || pools.iter().any(|p| p.token0 != WETH || p.token1 != USDC) {
        return Err(err(UNSUPPORTED));
    }
    Ok(pools
        .iter()
        .map(|p| (p.pool_id.clone(), p.clone()))
        .collect())
}

// The plan expires at deadline_ms, but BaseV3Split accepts equality at
// integer block timestamps. Encode the last second strictly before expiry.
fn last_valid_second(deadline_ms: u64, now_ms: u64) -> Result<u64> {
    if now_ms >= deadline_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    Ok((deadline_ms - 1) / 1_000)
}

#[allow(clippy::too_many_arguments)]
fn bind(
    ctx: &Context,
    snapshot: &SnapshotRef,
    pools: &[Pool],
    state: &BTreeMap<String, Pool>,
    executor: &Executor,
    now_ms: u64,
    plan_hash: &str,
    exact_out: bool,
    max_input: &Amount,
    min_output: &Amount,
    legs: [(&[xone_routing::Edge], &Amount, &Amount); 2],
) -> Result<BoundSwap> {
    validate_evm_scope(snapshot, pools, ctx)?;
    let deadline = last_valid_second(ctx.deadline_ms, now_ms)?;
    if now_ms < snapshot.block.timestamp_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    for account in [&ctx.caller, &ctx.recipient, &executor.target] {
        nonzero_address(account)?;
    }
    code_hash(&executor.code_sha256)?;
    let zero = match (ctx.sell_token.as_str(), ctx.buy_token.as_str()) {
        (WETH, USDC) => true,
        (USDC, WETH) => false,
        _ => return Err(err(UNSUPPORTED)),
    };
    if ctx.chain_key != "evm:8453"
        || executor.target == ctx.caller
        || executor.target == ctx.recipient
        || *min_output == Amount::zero()
    {
        return Err(err(UNSUPPORTED));
    }
    let slip = state
        .get(SLIP)
        .filter(|p| p.protocol == slipstream_context::PROFILE)
        .and_then(|p| p.slipstream_context.as_ref())
        .ok_or_else(|| err(UNSUPPORTED))?;
    let uni = state
        .get(UNI)
        .filter(|p| {
            p.protocol == "uniswap-v3"
                && p.adapter_version == "uniswap-v3/core-1"
                && p.fee_numerator == 500
                && p.fee_denominator == 1_000_000
        })
        .and_then(|p| p.v3.as_ref())
        .ok_or_else(|| err(UNSUPPORTED))?;
    if slip.view_origin != ctx.caller
        || slip.core.tick_spacing != 100
        || uni.tick_spacing != 10
        || uni.code_sha256 != "0d14cff6e9be9c1cf4ff7a4856a44e5d17b8a92db7e1f41f2fb5e73ad8b5419a"
        || !uni.implementation_code_sha256.is_empty()
    {
        return Err(err(UNSUPPORTED));
    }
    let [([a], _, _), ([b], _, _)] = legs else {
        return Err(err(UNSUPPORTED));
    };
    if a.pool_id == b.pool_id
        || legs.iter().any(|(edges, input, output)| {
            let edge = &edges[0];
            edge.zero_for_one != zero
                || edge.orca_two_hop
                || edge.to != ctx.buy_token
                || input.0.bits() > 255
                || output.0.bits() > 255
        })
    {
        return Err(err(UNSUPPORTED));
    }
    // Validate both deployment families, including the implementation,
    // fee modules and account roles. The executor also cannot alias a role.
    reverse::validate_base_slipstream_combination(state, [a, b].into_iter(), funds(ctx))?;
    reverse::validate_base_slipstream_combination(
        state,
        [a, b].into_iter(),
        Funds {
            sender: &ctx.caller,
            recipient: &executor.target,
        },
    )?;

    let mut selector = Keccak::v256();
    selector.update(b"execute(bool,bool,bool,address,address,uint256,uint256,uint256,uint256)");
    let mut digest = [0; 32];
    selector.finalize(&mut digest);
    let mut data = digest[..4].to_vec();
    for flag in [exact_out, zero, a.pool_id == SLIP] {
        data.extend(word(&u8::from(flag).into())?);
    }
    for account in [&ctx.caller, &ctx.recipient] {
        data.extend([0; 12]);
        data.extend(address(account)?);
    }
    for (_, input, output) in legs {
        data.extend(if exact_out { output } else { input }.to_be_bytes()?);
    }
    data.extend(if exact_out { max_input } else { min_output }.to_be_bytes()?);
    data.extend(word(&deadline.into())?);
    let mut bound = BoundSwap {
        transaction: Transaction {
            chain_key: ctx.chain_key.clone(),
            from: ctx.caller.clone(),
            to: executor.target.clone(),
            value: Amount::zero(),
            data: format!("0x{}", hex::encode(data)),
        },
        executor: executor.clone(),
        allowance: Allowance {
            token: ctx.sell_token.clone(),
            owner: ctx.caller.clone(),
            spender: executor.target.clone(),
            amount: max_input.clone(),
        },
        pool_state_hashes: BTreeMap::from([
            (SLIP.into(), hash(&state[SLIP])?),
            (UNI.into(), hash(&state[UNI])?),
        ]),
        min_output: min_output.clone(),
        max_input: max_input.clone(),
        exact_out,
        plan_hash: plan_hash.into(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("base-v3-split/1", &bound))?;
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::last_valid_second;

    #[test]
    fn inclusive_contract_deadline_respects_exclusive_quote_expiry() {
        assert!(last_valid_second(0, 0).is_err());
        for (expiry, last) in [(120_000, 119), (120_001, 120), (120_999, 120)] {
            assert_eq!(last_valid_second(expiry, expiry - 1).unwrap(), last);
            assert!(last_valid_second(expiry, expiry).is_err());
            assert!(last_valid_second(expiry, expiry + 1).is_err());
            assert!(last * 1_000 < expiry && (last + 1) * 1_000 >= expiry);
        }
    }
}
