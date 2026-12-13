//! Unsigned split and single-pool Slipstream calls for the pinned Base WETH/USDC deployments.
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
use xone_routing::{exact_out as reverse, Edge, Funds};

const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
const SLIP: &str = "0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59";
const UNI: &str = "0xd0b53d9277642d899df5c87a3966a349a798f224";
const UNSUPPORTED: &str = "EXECUTION_ADAPTER_UNSUPPORTED";
const SINGLE_ABI: &str = "executeSlipstream(bool,bool,address,address,uint256,uint256,uint256)";
const SPLIT_ABI: &str = "execute(bool,bool,bool,address,address,uint256,uint256,uint256,uint256)";
const SINGLE_DOMAIN: &str = "base-slipstream/1";
const SPLIT_DOMAIN: &str = "base-v3-split/1";

fn selector(signature: &str) -> [u8; 4] {
    let mut hash = Keccak::v256();
    hash.update(signature.as_bytes());
    let mut digest = [0; 32];
    hash.finalize(&mut digest);
    [digest[0], digest[1], digest[2], digest[3]]
}

/// Recover the binding domain only from a canonical, fixed-size executor call.
pub fn binding_domain(data: &str) -> Result<&'static str> {
    let mismatch = || err("BASE_V3_SPLIT_BINDING_MISMATCH");
    let body = data.strip_prefix("0x").ok_or_else(mismatch)?;
    let (signature, domain) = match body.len() {
        n if n == 2 * (4 + 7 * 32) => (SINGLE_ABI, SINGLE_DOMAIN),
        n if n == 2 * (4 + 9 * 32) => (SPLIT_ABI, SPLIT_DOMAIN),
        _ => return Err(mismatch()),
    };
    if !body.starts_with(&hex::encode(selector(signature)))
        || !body
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    {
        return Err(mismatch());
    }
    Ok(domain)
}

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

impl BoundSwap {
    /// Verify the commitment and selected pool identities before an RPC observation.
    pub fn verify_binding(&self) -> Result<()> {
        let domain = binding_domain(&self.transaction.data)?;
        let split = domain == SPLIT_DOMAIN;
        let pools = &self.pool_state_hashes;
        let mut payload = serde_json::to_value(self).map_err(|_| err("HASH_ENCODING"))?;
        payload["binding_hash"] = serde_json::Value::String(String::new());
        if pools.len() != if split { 2 } else { 1 }
            || !pools.contains_key(SLIP)
            || (split && !pools.contains_key(UNI))
            || pools.values().any(|digest| code_hash(digest).is_err())
            || hash(&(domain, payload))? != self.binding_hash
        {
            return Err(err("BASE_V3_SPLIT_BINDING_MISMATCH"));
        }
        Ok(())
    }
}

// Each entry point fixes its own arity. A split call cannot silently fall
// back to a single pool, even when the quote contains a valid direct route.
fn routes<const N: usize, T>(legs: &[T]) -> Result<&[T; N]> {
    legs.try_into().map_err(|_| err(UNSUPPORTED))
}

pub fn bind_exact_in(
    plan: &Plan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    bind_in::<2>(plan, pools, executor, now_ms)
}

pub fn bind_slipstream_exact_in(
    plan: &Plan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    bind_in::<1>(plan, pools, executor, now_ms)
}

fn bind_in<const N: usize>(
    plan: &Plan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    let allocation = &plan.allocation;
    if allocation.refund != Amount::zero() {
        return Err(err(UNSUPPORTED));
    }
    let legs = routes::<N, _>(&allocation.routes)?;
    let mut state = state(pools, N == 2)?;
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
        &legs
            .each_ref()
            .map(|leg| (&leg.path.edges[..], &leg.amount_in, &leg.amount_out)),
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
    bind_out::<2>(plan, pools, executor, now_ms)
}

pub fn bind_slipstream_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    bind_out::<1>(plan, pools, executor, now_ms)
}

fn bind_out<const N: usize>(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    let allocation = &plan.allocation;
    if allocation.gross_output() != &allocation.target_output {
        return Err(err(UNSUPPORTED));
    }
    let legs = routes::<N, _>(&allocation.routes)?;
    let mut state = state(pools, N == 2)?;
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
        &legs
            .each_ref()
            .map(|leg| (&leg.edges[..], &leg.amount_in, &leg.amount_out)),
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

fn state(pools: &[Pool], split: bool) -> Result<BTreeMap<String, Pool>> {
    let mut selected = BTreeMap::new();
    for pool in pools
        .iter()
        .filter(|p| p.pool_id == SLIP || (split && p.pool_id == UNI))
    {
        if pool.token0 != WETH
            || pool.token1 != USDC
            || selected
                .insert(pool.pool_id.clone(), pool.clone())
                .is_some()
        {
            return Err(err(UNSUPPORTED));
        }
    }
    if !selected.contains_key(SLIP) || (split && !selected.contains_key(UNI)) {
        return Err(err(UNSUPPORTED));
    }
    Ok(selected)
}

pub fn matches_slipstream_route(edges: &[Edge]) -> bool {
    matches!(edges, [edge] if edge.pool_id == SLIP && edge.protocol == slipstream_context::PROFILE)
}

/// Dispatch only the pinned pair of direct legs, in either execution order.
pub fn matches_routes(first: &[Edge], second: &[Edge]) -> bool {
    let ([a], [b]) = (first, second) else {
        return false;
    };
    let pair = |slip: &Edge, uni: &Edge| {
        slip.pool_id == SLIP
            && slip.protocol == slipstream_context::PROFILE
            && uni.pool_id == UNI
            && uni.protocol == crate::v3_swap::PROFILE
    };
    pair(a, b) || pair(b, a)
}

// The plan expires at deadline_ms, but BaseV3Split accepts equality at
// integer block timestamps. Encode the last second strictly before expiry.
fn last_valid_second(deadline_ms: u64, now_ms: u64) -> Result<u64> {
    if now_ms >= deadline_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    Ok((deadline_ms - 1) / 1_000)
}

fn validate_accounts(caller: &str, recipient: &str, executor: &str) -> Result<()> {
    for account in [caller, recipient, executor] {
        nonzero_address(account)?;
        // A single-pool snapshot omits UNI, but settlement reserves both pool addresses.
        if account.eq_ignore_ascii_case(UNI) {
            return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
        }
    }
    if executor == caller || executor == recipient {
        return Err(err(UNSUPPORTED));
    }
    Ok(())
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
    legs: &[(&[Edge], &Amount, &Amount)],
) -> Result<BoundSwap> {
    validate_evm_scope(snapshot, pools, ctx)?;
    let deadline = last_valid_second(ctx.deadline_ms, now_ms)?;
    if now_ms < snapshot.block.timestamp_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    validate_accounts(&ctx.caller, &ctx.recipient, &executor.target)?;
    code_hash(&executor.code_sha256)?;
    let zero = match (ctx.sell_token.as_str(), ctx.buy_token.as_str()) {
        (WETH, USDC) => true,
        (USDC, WETH) => false,
        _ => return Err(err(UNSUPPORTED)),
    };
    if ctx.chain_key != "evm:8453" || *min_output == Amount::zero() {
        return Err(err(UNSUPPORTED));
    }
    let slip = state
        .get(SLIP)
        .filter(|p| p.protocol == slipstream_context::PROFILE)
        .and_then(|p| p.slipstream_context.as_ref())
        .ok_or_else(|| err(UNSUPPORTED))?;
    if slip.view_origin != ctx.caller || slip.core.tick_spacing != 100 {
        return Err(err(UNSUPPORTED));
    }
    let (domain, signature, slip_first) = match legs {
        [(route, _, _)] if matches_slipstream_route(route) => (SINGLE_DOMAIN, SINGLE_ABI, None),
        [(first, _, _), (second, _, _)] if matches_routes(first, second) => {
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
            if uni.tick_spacing != 10
                || uni.code_sha256
                    != "0d14cff6e9be9c1cf4ff7a4856a44e5d17b8a92db7e1f41f2fb5e73ad8b5419a"
                || !uni.implementation_code_sha256.is_empty()
            {
                return Err(err(UNSUPPORTED));
            }
            (SPLIT_DOMAIN, SPLIT_ABI, Some(first[0].pool_id == SLIP))
        }
        _ => return Err(err(UNSUPPORTED)),
    };
    if legs.iter().any(|(edges, input, output)| {
        let edge = &edges[0];
        edge.zero_for_one != zero
            || edge.orca_two_hop
            || edge.to != ctx.buy_token
            || input.0.bits() > 255
            || output.0.bits() > 255
    }) {
        return Err(err(UNSUPPORTED));
    }
    // Validate the selected deployments, including the implementation,
    // fee modules and account roles. The executor also cannot alias a role.
    let edges = legs.iter().map(|(route, _, _)| &route[0]);
    reverse::validate_base_slipstream_combination(state, edges.clone(), funds(ctx))?;
    reverse::validate_base_slipstream_combination(
        state,
        edges,
        Funds {
            sender: &ctx.caller,
            recipient: &executor.target,
        },
    )?;

    let mut data = selector(signature).to_vec();
    for flag in [exact_out, zero].into_iter().chain(slip_first) {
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
        pool_state_hashes: state
            .iter()
            .map(|(id, pool)| Ok((id.clone(), hash(pool)?)))
            .collect::<Result<_>>()?,
        min_output: min_output.clone(),
        max_input: max_input.clone(),
        exact_out,
        plan_hash: plan_hash.into(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&(domain, &bound))?;
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_pool_roles_cannot_alias_the_other_pinned_pool() {
        let payer = "0x0000000000000000000000000000000000000033";
        let target = "0x0000000000000000000000000000000000002091";
        validate_accounts(payer, payer, target).unwrap();
        for (caller, recipient, executor) in [
            (UNI, payer, target),
            (payer, UNI, target),
            (payer, payer, UNI),
        ] {
            assert_eq!(
                validate_accounts(caller, recipient, executor)
                    .unwrap_err()
                    .0,
                "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"
            );
        }
    }

    #[test]
    fn domain_is_bound_to_selector_and_argument_count() {
        let single = format!("0xba7d4b8a{}", "00".repeat(7 * 32));
        let split = format!("0x16b28920{}", "00".repeat(9 * 32));
        assert_eq!(binding_domain(&single).unwrap(), SINGLE_DOMAIN);
        assert_eq!(binding_domain(&split).unwrap(), SPLIT_DOMAIN);
        assert!(binding_domain(&single.replace("ba7d4b8a", "16b28920")).is_err());
        assert!(binding_domain(&split.replace("16b28920", "ba7d4b8a")).is_err());
        assert!(binding_domain(&single.replace("00", "zz")).is_err());
    }

    #[test]
    fn replay_selects_only_the_two_pinned_pools_once() {
        let pool = |id: &str, token: &str| -> Pool {
            serde_json::from_value(serde_json::json!({
                "pool_id":id,"token0":token,"token1":USDC,"chain_key":"evm:8453",
                "protocol":"uniswap-v3","reserve0":"1","reserve1":"1","fee_numerator":500,
                "fee_denominator":1000000,"adapter_version":"uniswap-v3/core-1","token_behavior":"standard"
            })).unwrap()
        };
        let mut pools = vec![pool(UNI, WETH), pool("other", "other-token")];
        assert!(state(&pools, true).is_err());
        assert!(state(&pools, false).is_err());
        pools.push(pool(SLIP, WETH));
        let replay = state(&pools, true).unwrap();
        assert_eq!(replay.len(), 2);
        assert!(replay.contains_key(UNI) && replay.contains_key(SLIP));
        let direct = state(&pools, false).unwrap();
        assert_eq!(direct.len(), 1);
        assert!(direct.contains_key(SLIP));
        assert!(state(&pools[2..], false).is_ok());
        assert!(state(&[pool(SLIP, USDC)], false).is_err());
        pools.push(pool(UNI, WETH));
        assert!(state(&pools, true).is_err());
        pools.push(pool(SLIP, WETH));
        assert!(state(&pools, false).is_err());
    }

    #[test]
    fn only_direct_pinned_routes_match_in_either_order() {
        let edge = |id: &str, protocol: &str| Edge {
            pool_id: id.into(),
            protocol: protocol.into(),
            zero_for_one: true,
            to: USDC.into(),
            from_token: None,
            orca_two_hop: false,
        };
        let uni = [edge(UNI, crate::v3_swap::PROFILE)];
        let slip = [edge(SLIP, slipstream_context::PROFILE)];
        assert!(matches_slipstream_route(&slip));
        assert!(!matches_slipstream_route(&uni));
        assert!(!matches_slipstream_route(&[edge(
            UNI,
            slipstream_context::PROFILE
        )]));
        assert!(!matches_slipstream_route(&[edge(
            SLIP,
            crate::v3_swap::PROFILE
        )]));
        assert!(!matches_slipstream_route(&[
            slip[0].clone(),
            uni[0].clone()
        ]));
        assert!(routes::<1, _>(&[&slip, &uni]).is_err());
        assert!(routes::<2, _>(&[&slip]).is_err());
        assert!(matches_routes(&uni, &slip) && matches_routes(&slip, &uni));
        assert!(!matches_routes(&uni, &uni));
        assert!(!matches_routes(
            &slip,
            &[edge("other", crate::v3_swap::PROFILE)]
        ));
        assert!(!matches_routes(
            &slip,
            &[edge(UNI, slipstream_context::PROFILE)]
        ));
        assert!(!matches_routes(&slip, &[uni[0].clone(), slip[0].clone()]));
    }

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
