//! Unsigned, fixed-input calls to the Avalanche WAVAX/USDC LBPair executor.
//! ExactOut commits the reverse quote's input and a minimum physical delivery.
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
use xone_domain::{err, hash, lfj, Amount, Pool, Result, SnapshotRef};
use xone_routing::{exact_out as reverse, Edge, Funds};

const PAIR: &str = "0xd446eb1660f766d533beceef890df7a69d26f7d1";
const WAVAX: &str = "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7";
const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const UNSUPPORTED: &str = "EXECUTION_ADAPTER_UNSUPPORTED";
const MISMATCH: &str = "EXECUTION_QUOTE_MISMATCH";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub target: String,
    pub code_sha256: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    pub expected_output: Amount,
    pub output_surplus: Amount,
    pub exact_out: bool,
    pub plan_hash: String,
    pub binding_hash: String,
}

pub fn matches_route(edges: &[Edge]) -> bool {
    matches!(edges, [edge] if edge.pool_id == PAIR && edge.protocol == lfj::PROFILE)
}

pub fn bind_exact_in(
    plan: &Plan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    verify_plan_hash(plan)?;
    let [leg] = plan.allocation.routes.as_slice() else {
        return Err(err(UNSUPPORTED));
    };
    if plan.allocation.refund != Amount::zero() {
        return Err(err(UNSUPPORTED));
    }
    bind(
        &plan.context,
        &plan.snapshot,
        pools,
        executor,
        now_ms,
        &plan.plan_hash,
        &leg.path.edges,
        &leg.amount_in,
        &plan.min_buy_amount,
        &leg.amount_out,
        None,
    )
}

pub fn bind_exact_out(
    plan: &ExactOutPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    exact_out::verify(plan)?;
    let [leg] = plan.allocation.routes.as_slice() else {
        return Err(err(UNSUPPORTED));
    };
    bind(
        &plan.context,
        &plan.snapshot,
        pools,
        executor,
        now_ms,
        &plan.plan_hash,
        &leg.edges,
        &plan.allocation.required_input,
        &plan.min_buy_amount,
        plan.allocation.gross_output(),
        Some(leg),
    )
}

#[allow(clippy::too_many_arguments)]
fn bind(
    ctx: &Context,
    snapshot: &SnapshotRef,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
    plan_hash: &str,
    edges: &[Edge],
    input: &Amount,
    minimum: &Amount,
    delivery: &Amount,
    reverse_leg: Option<&reverse::ExactOutPathQuote>,
) -> Result<BoundSwap> {
    validate_evm_scope(snapshot, pools, ctx)?;
    if now_ms < snapshot.block.timestamp_ms || now_ms >= ctx.deadline_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    for account in [&ctx.caller, &ctx.recipient, &executor.target] {
        nonzero_address(account)?;
    }
    code_hash(&executor.code_sha256)?;
    let swap_for_y = match (ctx.sell_token.as_str(), ctx.buy_token.as_str()) {
        (WAVAX, USDC) => true,
        (USDC, WAVAX) => false,
        _ => return Err(err(UNSUPPORTED)),
    };
    if ctx.chain_key != "evm:43114"
        || executor.target == ctx.caller
        || executor.target == ctx.recipient
        || !matches_route(edges)
        || edges[0].zero_for_one != swap_for_y
        || edges[0].to != ctx.buy_token
        || edges[0].orca_two_hop
        || minimum > delivery
        || [input, minimum, delivery]
            .iter()
            .any(|a| !(1..=128).contains(&a.0.bits()))
    {
        return Err(err(UNSUPPORTED));
    }
    let pool = pools
        .iter()
        .find(|p| p.pool_id == PAIR)
        .ok_or_else(|| err(UNSUPPORTED))?;
    let pair = pool.lfj.as_ref().ok_or_else(|| err(UNSUPPORTED))?;
    if pool.token0 != WAVAX
        || pool.token1 != USDC
        || pair.bin_step != 20
        || pair.implementation != "0xee5a90098b270596ec35d637b30d908c862c86df"
        || pair.token0_code_sha256
            != "cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b"
        || pair.token1_code_sha256
            != "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b"
    {
        return Err(err(UNSUPPORTED));
    }
    let mut state = BTreeMap::from([(PAIR.to_owned(), pool.clone())]);
    let funds = Funds {
        sender: &ctx.caller,
        recipient: &ctx.recipient,
    };
    // Enforce clone, factory and implementation identities and prevent aliases
    // between the deployment roles and any participant, including the executor.
    reverse::validate_avalanche_lfj_combination(&state, edges.iter(), funds)?;
    reverse::validate_avalanche_lfj_combination(
        &state,
        edges.iter(),
        Funds {
            recipient: &executor.target,
            ..funds
        },
    )?;
    let surplus = if let Some(leg) = reverse_leg {
        let expected = reverse::evaluate_path(&mut state, edges, minimum, funds)?;
        if hash(&expected)? != hash(leg)?
            || &expected.amount_in != input
            || &expected.amount_out != delivery
        {
            return Err(err(MISMATCH));
        }
        Amount::checked(&delivery.0 - &minimum.0)?
    } else {
        if &xone_routing::evaluate_path_with_funds(&mut state, edges, input, funds)? != delivery {
            return Err(err(MISMATCH));
        }
        Amount::zero()
    };

    let exact_out = reverse_leg.is_some();
    let mut selector = Keccak::v256();
    selector.update(b"execute(bool,bool,address,address,uint256,uint256,uint256)");
    let mut digest = [0; 32];
    selector.finalize(&mut digest);
    let mut data = digest[..4].to_vec();
    for flag in [exact_out, swap_for_y] {
        data.extend(word(&u8::from(flag).into())?);
    }
    for account in [&ctx.caller, &ctx.recipient] {
        data.extend([0; 12]);
        data.extend(address(account)?);
    }
    data.extend(input.to_be_bytes()?);
    data.extend(minimum.to_be_bytes()?);
    // The contract accepts equality at integer seconds, plans expire exclusively.
    data.extend(word(&((ctx.deadline_ms - 1) / 1_000).into())?);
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
            amount: input.clone(),
        },
        pool_state_hashes: BTreeMap::from([(PAIR.into(), hash(pool)?)]),
        min_output: minimum.clone(),
        max_input: input.clone(),
        expected_output: delivery.clone(),
        output_surplus: surplus,
        exact_out,
        plan_hash: plan_hash.into(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("lfj-single/1", &bound))?;
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xone_domain::{scope_hash, Snapshot};
    use xone_optimizer::exact_out::ExactOutAllocation;

    #[test]
    fn exact_out_replays_surplus_and_never_approves_the_budget() {
        // Reuse the fee/oracle fixture with the fixed deployment identities.
        // The bins here are synthetic; the archive replay checks real state.
        let f: serde_json::Value = serde_json::from_reader(
            std::fs::File::open(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/lfj-exact-out.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut pool: Pool = serde_json::from_value(f["cases"][49]["pool"].clone()).unwrap();
        pool.chain_key = "evm:43114".into();
        pool.pool_id = PAIR.into();
        pool.token0 = WAVAX.into();
        pool.token1 = USDC.into();
        let state = pool.lfj.as_mut().unwrap();
        state.factory = "0x8e42f2f4101563bf679975178e880fd87d3efd4e".into();
        state.factory_code_sha256 =
            "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6".into();
        state.implementation = "0xee5a90098b270596ec35d637b30d908c862c86df".into();
        state.implementation_code_sha256 =
            "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c".into();
        state.code_sha256 =
            lfj::clone_sha256(&state.implementation, WAVAX, USDC, state.bin_step).unwrap();
        state.token0_code_sha256 =
            "cf07f3aad9dd1b07fe152671800a0e0aaf0ee5b6ff79f22e99a1bd2af30ddf7b".into();
        state.token1_code_sha256 =
            "ccab4c280b0a8e99df4bf4e2e5032339dd13caf00a881dafaed08a91fef6041b".into();
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let reference = &mut snapshot.reference;
        let now = state.timestamp * 1000;
        reference.block.hash = state.block_hash.clone();
        reference.block.number_or_slot = state.block_number;
        reference.block.timestamp_ms = now;
        reference.block.chain_key = pool.chain_key.clone();
        reference.adapter_set_hash = hash(&[lfj::ADAPTER]).unwrap();
        let pools = [pool];
        reference.scope_hash = scope_hash(&pools).unwrap();
        let ctx = Context {
            chain_key: "evm:43114".into(),
            caller: "0x000000000000000000000000000000000000feed".into(),
            recipient: "0x000000000000000000000000000000000000beef".into(),
            sell_token: USDC.into(),
            buy_token: WAVAX.into(),
            slippage_bps: 50,
            deadline_ms: now + 5000,
        };
        let executor = Executor {
            target: "0x0000000000000000000000000000000000002180".into(),
            code_sha256: "ab".repeat(32),
        };
        let edge = Edge {
            pool_id: PAIR.into(),
            protocol: lfj::PROFILE.into(),
            zero_for_one: false,
            to: WAVAX.into(),
            orca_two_hop: false,
            from_token: None,
        };
        let target = "10000".parse().unwrap();
        let route = reverse::evaluate_path(
            &mut BTreeMap::from([(PAIR.into(), pools[0].clone())]),
            &[edge],
            &target,
            Funds {
                sender: &ctx.caller,
                recipient: &ctx.recipient,
            },
        )
        .unwrap();
        let mut allocation = ExactOutAllocation {
            required_input: "3684".parse().unwrap(),
            target_output: target,
            gross_buy_amount: Some("10001".parse().unwrap()),
            input_budget: "5000".parse().unwrap(),
            unused_input_budget: "1316".parse().unwrap(),
            routes: vec![route],
        };
        let plan = exact_out::build(&ctx, &allocation, reference, "test").unwrap();
        let bound = bind_exact_out(&plan, &pools, &executor, now).unwrap();
        assert_eq!(bound.allowance.amount, allocation.required_input);
        assert!(bound.max_input < plan.max_sell_amount);
        assert_eq!(bound.output_surplus.to_string(), "1");
        assert_eq!(bound.min_output, allocation.target_output);
        let bytes = hex::decode(&bound.transaction.data[2..]).unwrap();
        assert_eq!(
            &bytes[4 + 6 * 32..],
            &word(&(ctx.deadline_ms / 1000 - 1).into()).unwrap()
        );
        assert!(bind_exact_out(&plan, &pools, &executor, ctx.deadline_ms).is_err());
        let alias = Executor {
            target: WAVAX.into(),
            ..executor.clone()
        };
        assert!(bind_exact_out(&plan, &pools, &alias, now).is_err());
        // Even a self-consistent commitment cannot invent a larger surplus.
        let wrong = "10002".parse::<Amount>().unwrap();
        allocation.routes[0].amount_out = wrong.clone();
        allocation.routes[0].amounts[1] = wrong.clone();
        allocation.gross_buy_amount = Some(wrong);
        let altered = exact_out::build(&ctx, &allocation, reference, "test").unwrap();
        assert_eq!(
            bind_exact_out(&altered, &pools, &executor, now)
                .unwrap_err()
                .0,
            MISMATCH
        );
    }
}
