//! Independent exact-output commitment. The original Router pulls actual input;
//! its unused allowance/budget is not an on-chain refund.
use crate::Context;
use num_bigint::BigUint;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use xone_domain::{err, hash, v2_swap, Amount, Result, SnapshotRef};
use xone_optimizer::exact_out::ExactOutAllocation;

pub const ENGINE: &str = "xone-router-exact-out/0.1";
const SHARED_BASIS_ENGINE: &str = "xone-router-exact-out-shared-basis/1";

fn managed_pool(protocol: &str) -> bool {
    matches!(
        protocol,
        "balancer-v2-managed-snapshot"
            | "balancer-v2-managed-fees"
            | xone_domain::managed_v2_state::PROTOCOL
            | xone_domain::managed_v2_schedule::PROTOCOL
            | xone_domain::managed_v2_bpt_state::PROTOCOL
            | xone_domain::managed_v2_circuit_state::PROTOCOL
    )
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactOutPlan {
    pub engine: String,
    pub context: Context,
    pub snapshot: SnapshotRef,
    pub allocation: ExactOutAllocation,
    pub min_buy_amount: Amount,
    pub max_sell_amount: Amount,
    pub economic_policy_hash: String,
    pub plan_hash: String,
}

/// Address interpretation is bound to the chain; Solana base58 is case-sensitive.
pub fn validate_chain_address(chain: &str, address: &str) -> Result<()> {
    xone_domain::validate_chain(chain)?;
    if chain.starts_with("solana:") {
        if address == xone_domain::pump::NATIVE_SOL {
            Ok(())
        } else {
            xone_domain::raydium::validate_pubkey(address).map(|_| ())
        }
    } else if chain.starts_with("evm:") {
        xone_domain::protocols::validate_address(address)
    } else {
        Err(err("EXACT_OUT_CHAIN_UNSUPPORTED"))
    }
}

pub fn build(
    context: &Context,
    allocation: &ExactOutAllocation,
    snapshot: &SnapshotRef,
    policy: &str,
) -> Result<ExactOutPlan> {
    let maximum = validate_plan(context, allocation, snapshot)?;
    crate::validate_policy(policy)?;
    let minimum = allocation.target_output.clone();
    let commitment = hash(&serde_json::json!({"engine": ENGINE, "context": context,
        "snapshot": snapshot, "allocation": allocation, "min_buy_amount": minimum,
        "max_sell_amount": maximum, "economic_policy_hash": policy}))?;
    Ok(ExactOutPlan {
        engine: ENGINE.into(),
        context: context.clone(),
        snapshot: snapshot.clone(),
        allocation: allocation.clone(),
        min_buy_amount: minimum,
        max_sell_amount: maximum,
        economic_policy_hash: policy.into(),
        plan_hash: commitment,
    })
}

/// Bind a mathematical basis to the request's real budget. An over-budget
/// basis can be replayed by a shared executor but cannot build an ordered call.
pub fn build_shared_basis(
    context: &Context,
    allocation: &ExactOutAllocation,
    snapshot: &SnapshotRef,
    policy: &str,
) -> Result<ExactOutPlan> {
    if allocation.required_input <= allocation.input_budget {
        return build(context, allocation, snapshot, policy);
    }
    if !context.chain_key.starts_with("evm:")
        || allocation.routes.len() < 2
        || allocation.input_budget == Amount::zero()
        || allocation.unused_input_budget != Amount::zero()
        || allocation.gross_buy_amount.is_some()
        || allocation.routes.iter().any(|route| {
            route.target_output.is_some() || route.edges.iter().any(|edge| edge.protocol != v2_swap::PROFILE)
        })
    {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    let mut plan = build(context, &funded_basis(allocation), snapshot, policy)?;
    plan.engine = SHARED_BASIS_ENGINE.into();
    plan.allocation = allocation.clone();
    plan.max_sell_amount = allocation.input_budget.clone();
    plan.plan_hash = hash(&(SHARED_BASIS_ENGINE, context, snapshot, allocation, policy))?;
    Ok(plan)
}

fn funded_basis(allocation: &ExactOutAllocation) -> ExactOutAllocation {
    let mut basis = allocation.clone();
    basis.input_budget = basis.required_input.clone();
    basis
}

// The ordinary binder is reused privately to recheck path and pool identity,
// and to reproduce the ordered mathematical allocation without a funding cap.
pub(super) fn replayable_shared_basis(plan: &ExactOutPlan) -> Result<Option<ExactOutPlan>> {
    if plan.engine != SHARED_BASIS_ENGINE {
        return Ok(None);
    }
    let expected = build_shared_basis(
        &plan.context, &plan.allocation, &plan.snapshot, &plan.economic_policy_hash,
    )?;
    if hash(&expected)? != hash(plan)? {
        return Err(err("PLAN_HASH_MISMATCH"));
    }
    build(
        &plan.context, &funded_basis(&plan.allocation), &plan.snapshot, &plan.economic_policy_hash,
    ).map(Some)
}

/// Check an allocation against the same rules used to make its commitment.
pub fn validate_candidate(context: &Context, allocation: &ExactOutAllocation, snapshot: &SnapshotRef) -> Result<()> {
    validate_plan(context, allocation, snapshot).map(|_| ())
}

/// Detect both deployments across the entire order, even if each route uses
/// only one. Route shape and factory identities are checked separately.
pub fn uses_pair_and_v3(chain: &str, allocation: &ExactOutAllocation) -> bool {
    let edges = || allocation.routes.iter().flat_map(|route| &route.edges);
    edges().any(|edge| xone_routing::exact_out::single_pair_profile(chain, &edge.protocol))
        && edges().any(|edge| {
            matches!(
                edge.protocol.as_str(),
                "uniswap-v3" | "pancake-v3" | xone_domain::pancake_bsc_lm::PROFILE
            ) || (chain == "evm:8453" && edge.protocol == xone_domain::slipstream_context::PROFILE)
        })
}

/// Standalone LM pools retain their original single-pool deployment policy.
pub fn uses_bsc_lm_paths(allocation: &ExactOutAllocation) -> bool {
    xone_routing::exact_out::uses_bsc_lm_paths(allocation.routes.iter().map(|r| r.edges.as_slice()))
}

pub fn uses_base_slipstream_paths(chain: &str, allocation: &ExactOutAllocation) -> bool {
    chain == "evm:8453"
        && xone_routing::exact_out::uses_base_slipstream_paths(
            allocation.routes.iter().map(|r| r.edges.as_slice()),
        )
}

pub fn uses_avalanche_lfj_paths(chain: &str, allocation: &ExactOutAllocation) -> bool {
    chain == "evm:43114"
        && xone_routing::exact_out::uses_avalanche_lfj_paths(
            allocation.routes.iter().map(|r| r.edges.as_slice()),
        )
}

fn validate_plan(context: &Context, allocation: &ExactOutAllocation, snapshot: &SnapshotRef) -> Result<Amount> {
    if context.chain_key != snapshot.block.chain_key
        || !(context.chain_key.starts_with("evm:") || context.chain_key.starts_with("solana:"))
        || context.slippage_bps > 10000
        || context.sell_token == context.buy_token
        || allocation.routes.is_empty()
        || allocation.target_output == Amount::zero()
        || allocation.required_input == Amount::zero()
        || allocation.required_input.0 > allocation.input_budget.0
        || allocation.unused_input_budget.0
            != &allocation.input_budget.0 - &allocation.required_input.0
    {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    let solana = context.chain_key.starts_with("solana:");
    if solana
        && [&context.caller, &context.recipient]
            .into_iter()
            .any(|a| xone_domain::raydium::validate_pubkey(a).is_err())
    {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    if solana
        && [
            &allocation.required_input,
            &allocation.target_output,
            allocation.gross_output(),
            &allocation.input_budget,
            &allocation.unused_input_budget,
        ]
        .into_iter()
        .any(|a| a.0.bits() > 64)
    {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    Amount::checked(allocation.gross_output().0.clone())?;
    for amount in [
        &allocation.required_input,
        &allocation.target_output,
        &allocation.input_budget,
        &allocation.unused_input_budget,
    ] {
        Amount::checked(amount.0.clone())?;
    }
    for address in [
        &context.caller,
        &context.recipient,
        &context.sell_token,
        &context.buy_token,
    ] {
        validate_chain_address(&context.chain_key, address)?;
    }
    let native = [&context.sell_token, &context.buy_token]
        .into_iter()
        .any(|a| a == xone_domain::singleton::ZERO_ADDRESS);
    if [&context.caller, &context.recipient]
        .into_iter()
        .any(|a| a == xone_domain::singleton::ZERO_ADDRESS)
    {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    let mut input = BigUint::from(0u8);
    let mut output = BigUint::from(0u8);
    let mut targeted = BigUint::from(0u8);
    let pair_v3_order = uses_pair_and_v3(&context.chain_key, allocation);
    let lm_order = uses_bsc_lm_paths(allocation);
    let slipstream_order = uses_base_slipstream_paths(&context.chain_key, allocation);
    let lfj_order = uses_avalanche_lfj_paths(&context.chain_key, allocation);
    if lm_order && context.chain_key != "evm:56" {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    let strict_v3_order = pair_v3_order || lm_order || slipstream_order || lfj_order;
    for route in &allocation.routes {
        let trident = route
            .edges
            .iter()
            .any(|edge| edge.protocol == xone_domain::trident::PROFILE);
        if trident
            && (solana
                || allocation.routes.len() != 1
                || route.edges.len() > 8
                || route.edges.iter().any(|edge| edge.protocol != xone_domain::trident::PROFILE))
        {
            return Err(err("EXACT_OUT_INVALID_PLAN"));
        }
        // An omitted unit vector denotes an all-token path. Only Trident
        // internal hops settle shares, and these must be explicit.
        let valid_units = if route.amount_units.is_empty() {
            !trident || route.edges.len() <= 1
        } else {
            route.amount_units.len() == route.amounts.len()
                && route.amount_units.iter().enumerate().all(|(i, unit)| {
                    if trident && i > 0 && i < route.edges.len() {
                        unit == "bentobox-share"
                    } else {
                        unit == "token-atom"
                    }
                })
        };
        if !valid_units {
            return Err(err("EXACT_OUT_INVALID_PLAN"));
        }
        xone_routing::validate_orca_two_hop_edges(&route.edges)?;
        if !solana && route.edges.iter().any(|edge| edge.orca_two_hop) {
            return Err(err("ORCA_TWO_HOP_PATH"));
        }
        if native
            && (route.edges.len() != 1
                || !matches!(
                    route.edges[0].protocol.as_str(),
                    "uniswap-v4-advanced" | "pancake-infinity-cl-advanced" | "pancake-infinity-bin"
                ))
        {
            return Err(err("EXACT_OUT_INVALID_PLAN"));
        }
        let atomic_programs = if solana && (2..=8).contains(&route.edges.len()) {
            route
                .edges
                .iter()
                .map(|edge| xone_domain::protocols::solana_atomic_swap_program(&edge.protocol))
                .collect::<Option<BTreeSet<_>>>()
        } else {
            None
        };
        if route.edges.is_empty()
            || route.tokens.len() != route.edges.len() + 1
            || route.amounts.len() != route.tokens.len()
            || route.tokens.first() != Some(&context.sell_token)
            || route.tokens.last() != Some(&context.buy_token)
            || route.amounts.first() != Some(&route.amount_in)
            || route.amounts.last() != Some(&route.amount_out)
            || route.amounts.iter().any(|a| *a == Amount::zero())
            || route.tokens.iter().collect::<BTreeSet<_>>().len() != route.tokens.len()
            || route
                .edges
                .iter()
                .map(|e| &e.pool_id)
                .collect::<BTreeSet<_>>()
                .len()
                != route.edges.len()
            || route
                .edges
                .iter()
                .zip(&route.tokens[1..])
                .enumerate()
                .any(|(index, (edge, to))| {
                    let curve = xone_domain::protocols::curve_exact_out(&edge.protocol);
                    !(managed_pool(&edge.protocol)
                        || curve
                        || xone_routing::exact_out::single_pair_profile(&context.chain_key, &edge.protocol)
                        || xone_domain::orca::supports_swap_profile(&edge.protocol)
                        || matches!(
                            edge.protocol.as_str(),
                            v2_swap::PROFILE
                                | xone_domain::trident::PROFILE
                                | "pancake-infinity-bin"
                                | "uniswap-v4"
                                | "pancake-infinity-cl"
                                | "uniswap-v4-advanced"
                                | "pancake-infinity-cl-advanced"
                                | "balancer-v2-stable2"
                                | "balancer-v2-weighted2-equal"
                                | "balancer-v2-weighted2-static"
                                | "balancer-v2-weighted-multi"
                                | "balancer-v2-composable-regular"
                                | xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
                                | "uniswap-v3"
                                | "pancake-v3"
                                | xone_domain::pancake_bsc_lm::PROFILE
                                | xone_domain::pancake_lm::PROFILE
                                | xone_domain::slipstream_context::PROFILE
                                | xone_domain::lfj::PROFILE
                                | xone_domain::meteora::PROFILE
                                | xone_domain::meteora_token2022::PROFILE
                                | xone_domain::meteora::REWARDS_PROFILE
                                | xone_domain::meteora::BITMAP_PROFILE
                                | xone_domain::meteora::ORDERS_PROFILE
                                | xone_domain::meteora::ONLY_Y_PROFILE
                                | xone_domain::pump::PROFILE
                                | xone_domain::pump::MIGRATION_PROFILE
                                | xone_domain::pump_amm::PROFILE
                                | xone_domain::pump_amm::BOOST_PROFILE
                                | xone_domain::raydium::PROFILE
                                | xone_domain::raydium::LEGACY_PROFILE
                                | "raydium-clmm-static"
                                | "raydium-clmm-rewards"
                                | "raydium-clmm-token-fee"
                                | "raydium-clmm-bitmap"
                                | "raydium-clmm-custom-seed"
                                | "raydium-clmm-dynamic"
                                | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                                | xone_domain::raydium_clmm::ADVANCED_PROFILE
                        ))
                        || ((managed_pool(&edge.protocol)
                            || curve
                            || (!slipstream_order && edge.protocol == xone_domain::slipstream_context::PROFILE)
                            || (!lfj_order && edge.protocol == xone_domain::lfj::PROFILE)
                            || xone_domain::orca::supports_swap_profile(&edge.protocol)
                            || matches!(
                                edge.protocol.as_str(),
                                "pancake-infinity-bin"
                                    | "uniswap-v4"
                                    | "pancake-infinity-cl"
                                    | "uniswap-v4-advanced"
                                    | "pancake-infinity-cl-advanced"
                                    | "balancer-v2-stable2"
                                    | "balancer-v2-weighted2-equal"
                                    | "balancer-v2-weighted2-static"
                                    | "balancer-v2-weighted-multi"
                                    | "balancer-v2-composable-regular"
                                    | xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
                                    | xone_domain::pancake_lm::PROFILE
                                    | xone_domain::meteora::PROFILE
                                    | xone_domain::meteora_token2022::PROFILE
                                    | xone_domain::meteora::REWARDS_PROFILE
                                    | xone_domain::meteora::BITMAP_PROFILE
                                    | xone_domain::meteora::ORDERS_PROFILE
                                    | xone_domain::meteora::ONLY_Y_PROFILE
                                    | xone_domain::pump::PROFILE
                                    | xone_domain::pump::MIGRATION_PROFILE
                                    | xone_domain::pump_amm::PROFILE
                                    | xone_domain::pump_amm::BOOST_PROFILE
                                    | xone_domain::raydium::PROFILE
                                    | xone_domain::raydium::LEGACY_PROFILE
                                    | "raydium-clmm-static"
                                    | "raydium-clmm-rewards"
                                    | "raydium-clmm-token-fee"
                                    | "raydium-clmm-bitmap"
                                    | "raydium-clmm-custom-seed"
                                    | "raydium-clmm-dynamic"
                                    | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
                                    | xone_domain::raydium_clmm::ADVANCED_PROFILE
                            ))
                            && route.edges.len() != 1
                            && atomic_programs.is_none())
                        || (solana
                            != (xone_domain::meteora::supports_profile(&edge.protocol)
                                || xone_domain::pump::supports_curve_profile(&edge.protocol)
                                || xone_domain::pump_amm::supports_profile(&edge.protocol)
                                || xone_domain::raydium::adapter(&edge.protocol).is_some()
                                || xone_domain::orca::supports_swap_profile(&edge.protocol)
                                || rayclmm_profile(&edge.protocol)))
                        || (if edge.protocol == "balancer-v2-weighted-multi"
                            || managed_pool(&edge.protocol)
                            || edge.protocol == "balancer-v2-composable-regular"
                            || edge.protocol == xone_domain::multi_asset::COMPOSABLE_V6_PROTOCOL
                            || (curve && edge.protocol != "curve-plain2-basic")
                        {
                            edge.from_token.as_deref() != Some(route.tokens[index].as_str())
                        } else {
                            edge.from_token.is_some()
                        })
                        || &edge.to != to
                })
        {
            return Err(err("EXACT_OUT_INVALID_PLAN"));
        }
        // Reserve deployment addresses across the order, including pure branches.
        let mixed_pair_v3 = xone_routing::exact_out::funded_mixed_pair_v3_path(
            &context.chain_key,
            &route.edges,
        );
        if strict_v3_order {
            let (pair, v3) = xone_routing::exact_out::mixed_pair_v3_factories(&context.chain_key)
                .ok_or_else(|| err("EXACT_OUT_INVALID_PLAN"))?;
            let implementation = xone_routing::exact_out::volatile_deployment(&context.chain_key)
                .map(|(_, address)| address);
            let deployment = |address: &str| {
                address == pair || address == v3 || Some(address) == implementation
                    || (slipstream_order && xone_routing::exact_out::base_slipstream_deployment_address(address))
                    || (lfj_order && xone_routing::exact_out::avalanche_lfj_deployment_address(address))
            };
            if route.tokens.iter().any(|token| {
                token == xone_domain::singleton::ZERO_ADDRESS || deployment(token)
            })
                || route.edges.iter().any(|edge| deployment(&edge.pool_id))
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            if deployment(&context.caller) || deployment(&context.recipient) {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
        // A direct leg of a split needs the same deployment binding as a multi-hop path.
        let strict_pair = route.edges.len() > 1 || allocation.routes.len() > 1;
        let volatile_path = strict_pair
            && xone_routing::exact_out::funded_volatile_path(&context.chain_key, &route.edges);
        let pancake_path =
            xone_routing::exact_out::funded_pancake_path(&context.chain_key, &route.edges);
        if volatile_path && !pair_v3_order {
            let (factory, implementation) = xone_routing::exact_out::volatile_deployment(&context.chain_key)
                .ok_or_else(|| err("EXACT_OUT_INVALID_PLAN"))?;
            if route.factory != factory
                || route.tokens.iter().any(|token| token == implementation)
                || route.edges.iter().any(|edge| edge.pool_id == implementation)
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            if context.caller == implementation || context.recipient == implementation {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
        for (index, edge) in route.edges.iter().enumerate() {
            if edge.pool_id.trim().is_empty() {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            let pair_edge = xone_routing::exact_out::single_pair_profile(&context.chain_key, &edge.protocol);
            // LFJ's token X/Y order is set at pool creation. It need not be
            // lexicographic. Cross-route validation binds the ordered pair.
            let lfj_edge = edge.protocol == xone_domain::lfj::PROFILE;
            if lfj_edge && (route.amounts[index].0.bits() > 128 || route.amounts[index + 1].0.bits() > 128) {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            if strict_v3_order || pair_edge {
                validate_chain_address(&context.chain_key, &edge.pool_id)?;
                if (strict_pair && pair_edge && !volatile_path && !pancake_path && !mixed_pair_v3)
                    || ((volatile_path || pancake_path || strict_v3_order)
                        && (route.tokens[index] == xone_domain::singleton::ZERO_ADDRESS
                            || (!lfj_edge && edge.zero_for_one != (route.tokens[index] < edge.to))))
                    || (pancake_path && route.factory != v2_swap::PANCAKE_FACTORY)
                    || edge.pool_id == route.factory
                    || [&edge.pool_id, &route.factory].into_iter().any(|address| {
                        address == xone_domain::singleton::ZERO_ADDRESS || route.tokens.contains(address)
                    })
                {
                    return Err(err("EXACT_OUT_INVALID_PLAN"));
                }
                if [&context.caller, &context.recipient].into_iter().any(|account| {
                    route.tokens.contains(account) || account == &edge.pool_id || account == &route.factory
                }) {
                    return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
                }
            }
            if xone_domain::protocols::curve_exact_out(&edge.protocol)
                && edge.pool_id != route.factory
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            if route.tokens.contains(&edge.pool_id) {
                match edge.protocol.as_str() {
                    xone_domain::managed_v2_bpt_state::PROTOCOL
                    | xone_domain::managed_v2_circuit_state::PROTOCOL => {
                        if edge.zero_for_one {
                            return Err(err("EXACT_OUT_INVALID_PLAN"));
                        }
                    }
                    "balancer-v2-composable-regular" => return Err(err("EXACT_OUT_INVALID_PLAN")),
                    protocol if managed_pool(protocol) => {
                        return Err(err("EXACT_OUT_INVALID_PLAN"));
                    }
                    _ => {}
                }
            }
            if matches!(
                edge.protocol.as_str(),
                "uniswap-v4"
                    | "pancake-infinity-cl"
                    | "uniswap-v4-advanced"
                    | "pancake-infinity-cl-advanced"
                    | "pancake-infinity-bin"
            ) {
                let (manager, id) = edge
                    .pool_id
                    .split_once('/')
                    .ok_or_else(|| err("EXACT_OUT_INVALID_PLAN"))?;
                if solana
                    || manager != route.factory
                    || manager == xone_domain::singleton::ZERO_ADDRESS
                    || !id.starts_with("0x")
                    || id.len() != 66
                    || id != id.to_ascii_lowercase()
                    || hex::decode(&id[2..]).is_err()
                {
                    return Err(err("EXACT_OUT_INVALID_PLAN"));
                }
            }
        }
        // Only a route that crosses factories omits its factory address.
        let mixed_factories = mixed_pair_v3
            || (lfj_order
                && route.edges.iter().any(|e| e.protocol == xone_domain::lfj::PROFILE)
                && route.edges.iter().any(|e| e.protocol == "uniswap-v3"))
            || (slipstream_order
                && route.edges.iter().any(|e| e.protocol == xone_domain::slipstream_context::PROFILE)
                && route.edges.iter().any(|e| e.protocol == "uniswap-v3"))
            || (!solana && route.edges.len() <= 8
                && xone_routing::exact_out::mixed_v2_v3_path(&route.edges));
        if route
            .edges
            .iter()
            .any(|e| matches!(e.protocol.as_str(), "uniswap-v3" | "pancake-v3"))
            && !mixed_factories
            && !(lm_order && xone_routing::exact_out::deployed_v3_path(&context.chain_key, &route.edges))
            && (solana
                || route
                    .edges
                    .iter()
                    .any(|e| e.protocol != route.edges[0].protocol))
        {
            return Err(err("EXACT_OUT_INVALID_PLAN"));
        }
        if let Some(target) = &route.target_output {
            let lfj_surplus = route.edges.last().is_some_and(|e| e.protocol == xone_domain::lfj::PROFILE);
            let single_pool_surplus = route.edges.len() == 1
                && (xone_domain::pump::supports_curve_profile(&route.edges[0].protocol)
                    || xone_domain::pump_amm::supports_profile(&route.edges[0].protocol))
                && route.edges[0].zero_for_one;
            let curve_underlying_surplus = context.chain_key == "evm:1"
                && route
                    .edges
                    .last()
                    .is_some_and(xone_routing::exact_out::curve_meta_underlying_edge);
            let curve_surplus = route
                .edges
                .last()
                .is_some_and(|edge| xone_domain::protocols::curve_exact_out_quote(&edge.protocol));
            let meteora_orders_surplus = route
                .edges
                .last()
                .is_some_and(|edge| edge.protocol == xone_domain::meteora::ORDERS_PROFILE);
            if !(trident || lfj_surplus || single_pool_surplus || curve_underlying_surplus || curve_surplus || meteora_orders_surplus)
                || *target == Amount::zero()
                || target.0 > route.amount_out.0
                || (target.0 == route.amount_out.0 && !meteora_orders_surplus)
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            Amount::checked(target.0.clone())?;
        }
        if let Some(programs) = &atomic_programs {
            let expected_factory = if programs.len() == 1 {
                programs.first().copied().unwrap_or_default()
            } else {
                ""
            };
            if route.factory != expected_factory
                || route
                    .tokens
                    .iter()
                    .any(|token| token == xone_domain::pump::NATIVE_SOL)
                || route.amounts.iter().any(|a| a.0.bits() > 64)
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            if [&context.caller, &context.recipient].into_iter().any(|account| {
                route.tokens.contains(account)
                    || programs.contains(account.as_str())
                    || route.edges.iter().any(|edge| &edge.pool_id == account)
            }) {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
            for edge in &route.edges {
                xone_domain::raydium::validate_pubkey(&edge.pool_id)?;
            }
        } else if solana {
            let pump = xone_domain::pump::supports_curve_profile(&route.edges[0].protocol);
            let amm = xone_domain::pump_amm::supports_profile(&route.edges[0].protocol);
            if (if pump {
                route.factory != xone_domain::pump::PROGRAM
                    || route.tokens[usize::from(route.edges[0].zero_for_one)]
                        != xone_domain::pump::NATIVE_SOL
                    || context.caller != context.recipient
            } else if amm {
                route.factory != xone_domain::pump_amm::PROGRAM
                    || route.tokens[usize::from(route.edges[0].zero_for_one)]
                        != xone_domain::pump_amm::WSOL
                    || route
                        .tokens
                        .contains(&xone_domain::pump::NATIVE_SOL.to_owned())
                    || context.caller != context.recipient
            } else if rayclmm_profile(&route.edges[0].protocol) {
                route.factory != xone_domain::raydium_clmm::PROGRAM_ID
                    || route
                        .tokens
                        .contains(&xone_domain::pump::NATIVE_SOL.to_owned())
            } else if xone_domain::orca::supports_swap_profile(&route.edges[0].protocol) {
                route.factory != xone_domain::orca::PROGRAM_ID
                    || route
                        .tokens
                        .contains(&xone_domain::pump::NATIVE_SOL.to_owned())
            } else if xone_domain::raydium::adapter(&route.edges[0].protocol).is_some() {
                route.factory != xone_domain::raydium::PROGRAM_ID
                    || route
                        .tokens
                        .contains(&xone_domain::pump::NATIVE_SOL.to_owned())
            } else {
                route.factory != xone_domain::meteora::PROGRAM
                    || route
                        .tokens
                        .contains(&xone_domain::pump::NATIVE_SOL.to_owned())
            }) || route.edges.len() != 1
                || [&context.caller, &context.recipient]
                    .into_iter()
                    .any(|funds| {
                        funds == &route.factory
                            || funds == &route.edges[0].pool_id
                            || route.tokens.contains(funds)
                    })
                || route.amounts.iter().any(|a| a.0.bits() > 64)
            {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
            xone_domain::raydium::validate_pubkey(&route.edges[0].pool_id)?;
        }
        targeted += &route.output_target().0;
        route.validate_intermediate_transfer_fees()?;
        for (token, surplus) in &route.intermediate_surplus {
            let Some(index) = route.tokens.iter().position(|intermediate| intermediate == token)
            else {
                return Err(err("EXACT_OUT_INVALID_INTERMEDIATE_SURPLUS"));
            };
            if index == 0
                || index >= route.edges.len()
                || surplus == &Amount::zero()
            {
                return Err(err("EXACT_OUT_INVALID_INTERMEDIATE_SURPLUS"));
            }
            let edge = &route.edges[index - 1];
            let directional_surplus = edge.zero_for_one
                && (xone_domain::pump::supports_curve_profile(&edge.protocol)
                    || xone_domain::pump_amm::supports_profile(&edge.protocol));
            if edge.protocol != xone_domain::lfj::PROFILE
                && !(context.chain_key == "evm:1"
                    && xone_routing::exact_out::curve_meta_underlying_edge(edge))
                && !xone_domain::protocols::curve_exact_out_quote(&edge.protocol)
                && edge.protocol != xone_domain::meteora::ORDERS_PROFILE
                && !directional_surplus
            {
                return Err(err("EXACT_OUT_INVALID_INTERMEDIATE_SURPLUS"));
            }
            let delivered = Amount::checked(&route.amounts[index].0 + &surplus.0)?;
            if edge.protocol == xone_domain::lfj::PROFILE && delivered.0.bits() > 128 {
                return Err(err("EXACT_OUT_INVALID_INTERMEDIATE_SURPLUS"));
            }
        }
        for amount in &route.amounts {
            Amount::checked(amount.0.clone())?;
        }
        for token in &route.tokens {
            validate_chain_address(&context.chain_key, token)?;
        }
        if mixed_factories {
            if !route.factory.is_empty() {
                return Err(err("EXACT_OUT_INVALID_PLAN"));
            }
        } else if atomic_programs.is_none() || !route.factory.is_empty() {
            validate_chain_address(&context.chain_key, &route.factory)?;
        }
        input += &route.amount_in.0;
        output += &route.amount_out.0;
    }
    // Per-route validation above binds the chain, token sequence and accounts.
    // Reuse the optimizer's cross-route identities for independently built plans.
    if lm_order || slipstream_order || lfj_order
        || (allocation.routes.len() > 1
            && allocation.routes.iter().flat_map(|r| &r.edges).any(|edge| {
                xone_routing::exact_out::single_pair_profile(&context.chain_key, &edge.protocol)
            }))
    {
        xone_optimizer::exact_out::validate_pair_split(&context.chain_key, &allocation.routes)
            .map_err(|_| err("EXACT_OUT_INVALID_PLAN"))?;
    }
    let actual = allocation.gross_output();
    allocation.intermediate_surplus()?;
    if allocation
        .gross_buy_amount
        .as_ref()
        .is_some_and(|gross| gross.0 <= allocation.target_output.0)
        || input != allocation.required_input.0
        || targeted != allocation.target_output.0
        || output != actual.0
        || output < targeted
    {
        return Err(err("EXACT_OUT_INVALID_PLAN"));
    }
    // Round upward, then cap by the user's hard budget. Wide intermediate math
    // permits an input close to uint256::MAX without overflowing before the cap.
    let mut maximum = maximum_input(
        &allocation.required_input,
        &allocation.input_budget,
        context.slippage_bps,
    )?;
    if let [route] = allocation.routes.as_slice() {
        if xone_routing::uses_singleton_signed_execution(&route.edges) {
            // The executor and the pool manager settle signed 128-bit deltas.
            // Commit the executable cap before publishing the quote.
            xone_routing::validate_singleton_execution_amount(&allocation.required_input)?;
            xone_routing::validate_singleton_execution_amount(&allocation.target_output)?;
            let cap = Amount::checked(xone_routing::MAX_SINGLETON_EXECUTION_AMOUNT.into())?;
            maximum = maximum.min(cap);
        }
    }
    Ok(maximum)
}

pub(crate) fn maximum_input(
    required: &Amount,
    budget: &Amount,
    slippage_bps: u16,
) -> Result<Amount> {
    let slippage_cap = (&required.0 * BigUint::from(10000u32 + u32::from(slippage_bps))
        + BigUint::from(9999u32))
        / BigUint::from(10000u32);
    Amount::checked(slippage_cap.min(budget.0.clone()))
}

pub fn verify(plan: &ExactOutPlan) -> Result<()> {
    let expected = build(
        &plan.context,
        &plan.allocation,
        &plan.snapshot,
        &plan.economic_policy_hash,
    )?;
    if plan.engine != ENGINE
        || plan.min_buy_amount != expected.min_buy_amount
        || plan.max_sell_amount != expected.max_sell_amount
        || plan.plan_hash != expected.plan_hash
    {
        return Err(err("PLAN_HASH_MISMATCH"));
    }
    Ok(())
}

fn rayclmm_profile(protocol: &str) -> bool {
    matches!(
        protocol,
        "raydium-clmm-static"
            | "raydium-clmm-rewards"
            | "raydium-clmm-token-fee"
            | "raydium-clmm-bitmap"
            | "raydium-clmm-custom-seed"
            | "raydium-clmm-dynamic"
            | xone_domain::raydium_clmm::LIMIT_ORDERS_PROFILE
            | xone_domain::raydium_clmm::ADVANCED_PROFILE
    )
}
