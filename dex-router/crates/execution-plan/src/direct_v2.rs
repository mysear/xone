//! One fixed-amount DirectV2Swap call. The configured executor and parser
//! deployment must still be checked against the execution image before signing.
use crate::{
    address,
    bound_v2::{code_hash, nonzero_address},
    bound_v2_exact_out::validate_evm_scope,
    exact_out,
    ordered_v2::SplitPlan,
    verify_plan_hash, word, Transaction,
};
use serde::{Deserialize, Serialize};
use tiny_keccak::{Hasher, Keccak};
use xone_domain::{err, hash, v2_swap, Amount, Pool, Result};
use xone_optimizer::{evaluate_allocation_with_funds, exact_out as reverse};
use xone_routing::{exact_out as routes, Funds};

const UNSUPPORTED: &str = "EXECUTION_ADAPTER_UNSUPPORTED";
const MISMATCH: &str = "EXECUTION_ALLOCATION_MISMATCH";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Executor {
    pub chain_key: String,
    pub target: String,
    pub code_sha256: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundSwap {
    pub transaction: Transaction,
    pub executor: Executor,
    pub pool_id: String,
    pub pool_state_hash: String,
    pub plan_hash: String,
    pub amount_in: Amount,
    pub amount_out: Amount,
    pub binding_hash: String,
}

/// Accept only funded profiles with synchronized balances. DirectV2Swap
/// checks this again on chain before transferring any input to the pair.
fn check_pool(pool: &Pool, accounts: [&str; 3]) -> Result<()> {
    if !routes::single_pair_profile(&pool.chain_key, &pool.protocol)
        || !routes::funded_combination_pool(pool)
    {
        return Err(err(UNSUPPORTED));
    }
    let balances =
        if let Some((factory, implementation)) = routes::volatile_deployment(&pool.chain_key) {
            let state = pool.stable.as_ref().ok_or_else(|| err(UNSUPPORTED))?;
            for digest in [
                &state.code_sha256,
                &state.factory_code_sha256,
                &state.implementation_code_sha256,
            ] {
                code_hash(digest)?;
            }
            if accounts.contains(&factory) || accounts.contains(&implementation) {
                return Err(err("EXECUTION_FUNDS_CONTEXT"));
            }
            state.raw_balances().ok_or_else(|| err(UNSUPPORTED))?
        } else {
            let state = pool
                .v2
                .as_ref()
                .and_then(|p| p.swap.as_ref())
                .ok_or_else(|| err(UNSUPPORTED))?;
            if !state.unlocked || accounts.contains(&v2_swap::PANCAKE_FACTORY) {
                return Err(err(UNSUPPORTED));
            }
            [&state.raw_balance0, &state.raw_balance1]
        };
    if balances != [&pool.reserve0, &pool.reserve1] {
        return Err(err("EXECUTION_POOL_BALANCE_MISMATCH"));
    }
    Ok(())
}

/// Recompute the complete allocation using the committed payer and recipient.
/// The ExactOut budget and unused allowance are never sent to the executor.
pub fn bind(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<BoundSwap> {
    let (ctx, snapshot, plan_hash, edges, input, output) = match plan {
        SplitPlan::ExactIn(p) => {
            verify_plan_hash(p)?;
            let [leg] = p.allocation.routes.as_slice() else {
                return Err(err(UNSUPPORTED));
            };
            if p.allocation.refund != Amount::zero() || leg.amount_out < p.min_buy_amount {
                return Err(err(MISMATCH));
            }
            (
                &p.context,
                &p.snapshot,
                &p.plan_hash,
                &leg.path.edges,
                &leg.amount_in,
                &leg.amount_out,
            )
        }
        SplitPlan::ExactOut(p) => {
            exact_out::verify(p)?;
            let a = &p.allocation;
            let [leg] = a.routes.as_slice() else {
                return Err(err(UNSUPPORTED));
            };
            if a.required_input > p.max_sell_amount
                || leg.amount_out != a.target_output
                || a.target_output != p.min_buy_amount
                || a.gross_output() != &a.target_output
            {
                return Err(err(MISMATCH));
            }
            (
                &p.context,
                &p.snapshot,
                &p.plan_hash,
                &leg.edges,
                &a.required_input,
                &a.target_output,
            )
        }
    };
    let [edge] = edges.as_slice() else {
        return Err(err(UNSUPPORTED));
    };
    validate_evm_scope(snapshot, pools, ctx)?;
    if now_ms < snapshot.block.timestamp_ms || now_ms >= ctx.deadline_ms {
        return Err(err("INVALID_EXECUTION_DEADLINE"));
    }
    code_hash(&executor.code_sha256)?;
    let pool = pools
        .iter()
        .find(|p| p.pool_id == edge.pool_id)
        .ok_or_else(|| err(UNSUPPORTED))?;
    let accounts = [
        ctx.caller.as_str(),
        ctx.recipient.as_str(),
        executor.target.as_str(),
    ];
    check_pool(pool, accounts)?;
    for account in accounts {
        nonzero_address(account)?;
        if account == pool.pool_id || account == pool.token0 || account == pool.token1 {
            return Err(err("EXECUTION_FUNDS_CONTEXT"));
        }
    }
    let (sell, buy) = if edge.zero_for_one {
        (&pool.token0, &pool.token1)
    } else {
        (&pool.token1, &pool.token0)
    };
    if executor.chain_key != ctx.chain_key
        || executor.target == ctx.caller
        || executor.target == ctx.recipient
        || edge.protocol != pool.protocol
        || edge.to != *buy
        || edge.orca_two_hop
        || sell != &ctx.sell_token
        || buy != &ctx.buy_token
        || edge.from_token.as_ref().is_some_and(|t| t != sell)
        || input == &Amount::zero()
        || output == &Amount::zero()
    {
        return Err(err(UNSUPPORTED));
    }
    let funds = Funds {
        sender: &ctx.caller,
        recipient: &ctx.recipient,
    };
    match plan {
        SplitPlan::ExactIn(p) => {
            let replay = evaluate_allocation_with_funds(
                pools,
                &p.allocation.routes,
                &Amount::zero(),
                funds,
            )?;
            if hash(&replay)? != hash(&p.allocation)? {
                return Err(err(MISMATCH));
            }
        }
        SplitPlan::ExactOut(p) => {
            let proposal = reverse::ExactOutProposal {
                edges: edges.clone(),
                amount_out: output.clone(),
            };
            let replay = reverse::evaluate_allocation(
                pools,
                &[proposal],
                output,
                &p.allocation.input_budget,
                funds,
            )?;
            if hash(&replay)? != hash(&p.allocation)? {
                return Err(err(MISMATCH));
            }
        }
    }
    let mut selector = Keccak::v256();
    selector.update(b"swap(address,address,address,address,uint256,uint256,uint256)");
    let mut digest = [0; 32];
    selector.finalize(&mut digest);
    let mut data = digest[..4].to_vec();
    for account in [&pool.pool_id, sell, buy, &ctx.recipient] {
        data.extend([0; 12]);
        data.extend(address(account)?);
    }
    data.extend(input.to_be_bytes()?);
    data.extend(output.to_be_bytes()?);
    // Plan expiry is exclusive; the contract accepts equality in integer seconds.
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
        pool_id: pool.pool_id.clone(),
        pool_state_hash: hash(pool)?,
        plan_hash: plan_hash.clone(),
        amount_in: input.clone(),
        amount_out: output.clone(),
        binding_hash: String::new(),
    };
    bound.binding_hash = hash(&("direct-v2/1", &bound))?;
    Ok(bound)
}

pub fn validate(
    bound: &BoundSwap,
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &Executor,
    now_ms: u64,
) -> Result<()> {
    let expected = bind(plan, pools, executor, now_ms)?;
    if hash(bound)? != hash(&expected)? {
        return Err(err("EXECUTION_BINDING_MISMATCH"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Context;
    use xone_domain::{scope_hash, Snapshot};
    use xone_routing::Edge;

    #[test]
    fn exact_out_spends_the_replayed_input_and_rejects_tampering() {
        let cases: serde_json::Value = serde_json::from_reader(
            std::fs::File::open(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/velodrome-v2-quotes.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut pool: Pool = serde_json::from_value(cases["cases"][0]["pool"].clone()).unwrap();
        let reserves = (pool.reserve0.clone(), pool.reserve1.clone());
        let state = pool.stable.as_mut().unwrap();
        let (factory, implementation) = routes::volatile_deployment("evm:10").unwrap();
        state.factory = factory.into();
        state.implementation = implementation.into();
        state.implementation_code_sha256 = "de".repeat(32);
        state.raw_balance0 = Some(reserves.0);
        state.raw_balance1 = Some(reserves.1);
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let reference = &mut snapshot.reference;
        reference.block.chain_key = pool.chain_key.clone();
        reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
        let now = reference.block.timestamp_ms;
        let ctx = Context {
            chain_key: pool.chain_key.clone(),
            caller: "0x000000000000000000000000000000000000feed".into(),
            recipient: "0x000000000000000000000000000000000000beef".into(),
            sell_token: pool.token0.clone(),
            buy_token: pool.token1.clone(),
            slippage_bps: 100,
            deadline_ms: now + 5000,
        };
        let executor = Executor {
            chain_key: pool.chain_key.clone(),
            target: "0x0000000000000000000000000000000000002180".into(),
            code_sha256: "bc".repeat(32),
        };
        let output: Amount = "10000".parse().unwrap();
        let proposal = reverse::ExactOutProposal {
            edges: vec![Edge {
                pool_id: pool.pool_id.clone(),
                protocol: pool.protocol.clone(),
                zero_for_one: true,
                to: pool.token1.clone(),
                orca_two_hop: false,
                from_token: None,
            }],
            amount_out: output.clone(),
        };
        let mut pools = [pool];
        reference.scope_hash = scope_hash(&pools).unwrap();
        let allocation = reverse::evaluate_allocation(
            &pools,
            &[proposal],
            &output,
            &"50000".parse().unwrap(),
            Funds {
                sender: &ctx.caller,
                recipient: &ctx.recipient,
            },
        )
        .unwrap();
        let plan = exact_out::build(&ctx, &allocation, reference, "test").unwrap();
        let split = SplitPlan::ExactOut(plan.clone());
        let mut bound = bind(&split, &pools, &executor, now).unwrap();
        validate(&bound, &split, &pools, &executor, now).unwrap();
        assert!(bound.amount_in < plan.max_sell_amount);
        let bytes = hex::decode(&bound.transaction.data[2..]).unwrap();
        assert_eq!(
            &bytes[132..164],
            &allocation.required_input.to_be_bytes().unwrap()
        );
        assert_eq!(&bytes[164..196], &output.to_be_bytes().unwrap());
        assert_eq!(
            &bytes[196..],
            &word(&(ctx.deadline_ms / 1000 - 1).into()).unwrap()
        );
        bound.transaction.data.push_str("00");
        assert!(validate(&bound, &split, &pools, &executor, now).is_err());
        assert!(bind(&split, &pools, &executor, ctx.deadline_ms).is_err());
        let alias = Executor {
            target: ctx.recipient.clone(),
            ..executor.clone()
        };
        assert!(bind(&split, &pools, &alias, now).is_err());
        let mut wrong = plan;
        wrong.allocation.routes[0].edges[0].zero_for_one = false;
        assert!(bind(&SplitPlan::ExactOut(wrong), &pools, &executor, now).is_err());
        pools[0].stable.as_mut().unwrap().raw_balance0 = None;
        assert!(bind(&split, &pools, &executor, now).is_err());
    }
}
