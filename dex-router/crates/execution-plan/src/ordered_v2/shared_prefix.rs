use super::{addr_word, append_path, small, transaction, SplitExecutor, SplitPlan};
use crate::{exact_out::maximum_input, minimum_output, Context, Transaction};
use serde::{Deserialize, Serialize};
use xone_domain::{err, hash, Amount, Pool, Result};
use xone_optimizer::shared_v2::{
    quote_prefix, quote_prefix_exact_out, replay_prefix, replay_prefix_exact_out, SharedFlowQuote,
    PREFIX_CANDIDATE_VERSION,
};
use xone_routing::Funds;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundSharedPrefix {
    pub basis_plan: SplitPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_candidate: Option<SharedFlowQuote>,
    pub executor: SplitExecutor,
    pub transaction: Transaction,
    pub step_pools: Vec<Vec<String>>,
    pub fork_token: String,
    pub intermediate_amount: Amount,
    pub sell_amount: Amount,
    pub buy_amount: Amount,
    pub max_sell_amount: Amount,
    pub min_buy_amount: Amount,
    pub candidate_hash: String,
    pub pool_state_hash: String,
    pub binding_hash: String,
}

impl BoundSharedPrefix {
    pub fn context(&self) -> &Context {
        match &self.basis_plan {
            SplitPlan::ExactIn(plan) => &plan.context,
            SplitPlan::ExactOut(plan) => &plan.context,
        }
    }
}

pub fn bind(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
) -> Result<BoundSharedPrefix> {
    bind_inner(plan, pools, executor, allowed, None)
}

pub fn bind_candidate(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
    candidate: &SharedFlowQuote,
) -> Result<BoundSharedPrefix> {
    bind_inner(plan, pools, executor, allowed, Some(candidate))
}

fn bind_inner(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
    committed: Option<&SharedFlowQuote>,
) -> Result<BoundSharedPrefix> {
    let pool_state_hash = super::bind_shared_pool_state(plan, pools, executor, allowed)?;
    let (candidate, context, plan_hash, paths, budget) = match plan {
        SplitPlan::ExactIn(plan) => {
            if plan.allocation.gross_buy_amount != plan.allocation.net_buy_amount {
                return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
            }
            (
                match committed {
                    Some(candidate) => replay_prefix(pools, &plan.allocation, candidate),
                    None => quote_prefix(pools, &plan.allocation),
                },
                &plan.context,
                &plan.plan_hash,
                plan.allocation
                    .routes
                    .iter()
                    .map(|route| route.path.tokens.as_slice())
                    .collect::<Vec<_>>(),
                None,
            )
        }
        SplitPlan::ExactOut(plan) => (
            {
                let funds = Funds {
                    sender: &plan.context.caller,
                    recipient: &plan.context.recipient,
                };
                match committed {
                    Some(candidate) => replay_prefix_exact_out(pools, &plan.allocation, funds, candidate),
                    None => quote_prefix_exact_out(pools, &plan.allocation, funds),
                }
            },
            &plan.context,
            &plan.plan_hash,
            plan.allocation
                .routes
                .iter()
                .map(|route| route.tokens.as_slice())
                .collect(),
            Some(&plan.allocation.input_budget),
        ),
    };
    let candidate = candidate.ok_or_else(|| err("EXECUTION_SHARED_PREFIX_UNAVAILABLE"))?;
    let candidate_hash = hash(&(PREFIX_CANDIDATE_VERSION, plan_hash, &candidate))?;
    let exact_out = budget.is_some();
    let (max_sell_amount, min_buy_amount) = if let Some(budget) = budget {
        (
            maximum_input(&candidate.sell_amount, budget, context.slippage_bps)?,
            candidate.buy_amount.clone(),
        )
    } else {
        (
            candidate.sell_amount.clone(),
            minimum_output(&candidate.buy_amount, context.slippage_bps)?,
        )
    };

    let (prefix, branches) = candidate
        .steps
        .split_first()
        .ok_or_else(|| err("EXECUTION_PATH_MISMATCH"))?;
    let prefix_hops = prefix.edges.len();
    let prefix_tokens = &paths[0][..=prefix_hops];
    let branch_paths = paths
        .iter()
        .map(|route| &route[prefix_hops..])
        .collect::<Vec<_>>();

    // execute(bool,address,uint256,uint256,uint256,(uint256,uint256,address[])[],address[])
    let mut bytes = vec![0xe4, 0x33, 0xd6, 0x6a];
    bytes.extend(small(usize::from(exact_out)));
    bytes.extend(addr_word(&context.recipient)?);
    bytes.extend(max_sell_amount.to_be_bytes()?);
    bytes.extend(min_buy_amount.to_be_bytes()?);
    bytes.extend(Amount((context.deadline_ms / 1000).into()).to_be_bytes()?);
    let mut encoded_branches = Vec::new();
    encoded_branches.extend(small(branches.len()));
    let mut offset = 32 * branches.len();
    for path in &branch_paths {
        encoded_branches.extend(small(offset));
        offset += 32 * (4 + path.len());
    }
    for (branch, path) in branches.iter().zip(branch_paths) {
        encoded_branches.extend(branch.amount_in.to_be_bytes()?);
        let output = if exact_out {
            branch.amount_out.clone()
        } else {
            Amount::zero()
        };
        encoded_branches.extend(output.to_be_bytes()?);
        encoded_branches.extend(small(96));
        append_path(&mut encoded_branches, path)?;
    }
    bytes.extend(small(7 * 32));
    bytes.extend(small(7 * 32 + encoded_branches.len()));
    bytes.extend(encoded_branches);
    append_path(&mut bytes, prefix_tokens)?;
    let transaction = transaction(context, &executor.target, &bytes);
    let step_pools = candidate
        .steps
        .iter()
        .map(|step| step.edges.iter().map(|edge| edge.pool_id.clone()).collect())
        .collect::<Vec<Vec<_>>>();
    let binding_hash = hash(&(
        "xone-bound-shared-v2-prefix/1",
        &candidate_hash,
        executor,
        &pool_state_hash,
        &transaction,
        &step_pools,
    ))?;
    Ok(BoundSharedPrefix {
        basis_plan: plan.clone(),
        committed_candidate: committed.cloned(),
        executor: executor.clone(),
        transaction,
        step_pools,
        fork_token: prefix_tokens[prefix_hops].clone(),
        intermediate_amount: prefix.amount_out.clone(),
        sell_amount: candidate.sell_amount,
        buy_amount: candidate.buy_amount,
        max_sell_amount,
        min_buy_amount,
        candidate_hash,
        pool_state_hash,
        binding_hash,
    })
}

pub fn validate(
    bound: &BoundSharedPrefix,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
) -> Result<()> {
    let expected = bind_inner(
        &bound.basis_plan, pools, executor, allowed, bound.committed_candidate.as_ref(),
    )?;
    if hash(&expected)? != hash(bound)? {
        return Err(err("EXECUTION_BINDING_MISMATCH"));
    }
    Ok(())
}
