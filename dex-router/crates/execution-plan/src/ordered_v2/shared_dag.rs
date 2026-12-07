use super::{addr_word, small, transaction, SplitExecutor, SplitPlan};
use crate::{exact_out::maximum_input, minimum_output, Context, Transaction};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{err, hash, Amount, Pool, Result};
use xone_optimizer::shared_v2::{dag, SharedFlowQuote};
use xone_routing::Funds;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BoundSharedDag {
    pub basis_plan: SplitPlan,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub committed_candidate: Option<SharedFlowQuote>,
    pub executor: SplitExecutor,
    pub transaction: Transaction,
    pub step_pools: Vec<Vec<String>>,
    pub intermediate_tokens: Vec<String>,
    pub sell_amount: Amount,
    pub buy_amount: Amount,
    pub max_sell_amount: Amount,
    pub min_buy_amount: Amount,
    pub candidate_hash: String,
    pub pool_state_hash: String,
    pub binding_hash: String,
}

impl BoundSharedDag {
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
) -> Result<BoundSharedDag> {
    bind_inner(plan, pools, executor, allowed, None)
}

pub fn bind_candidate(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
    candidate: &SharedFlowQuote,
) -> Result<BoundSharedDag> {
    bind_inner(plan, pools, executor, allowed, Some(candidate))
}

fn bind_inner(
    plan: &SplitPlan,
    pools: &[Pool],
    executor: &SplitExecutor,
    allowed: &[String],
    committed: Option<&SharedFlowQuote>,
) -> Result<BoundSharedDag> {
    let pool_state_hash = super::bind_shared_pool_state(plan, pools, executor, allowed)?;
    let (candidate, context, plan_hash, budget) = match plan {
        SplitPlan::ExactIn(plan) => {
            if plan.allocation.gross_buy_amount != plan.allocation.net_buy_amount {
                return Err(err("EXECUTION_ADAPTER_UNSUPPORTED"));
            }
            (
                match committed {
                    Some(candidate) => dag::replay_candidate_exact_in(pools, &plan.allocation, candidate),
                    None => dag::quote_exact_in(pools, &plan.allocation),
                },
                &plan.context,
                &plan.plan_hash,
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
                    Some(candidate) => dag::replay_candidate_exact_out(pools, &plan.allocation, funds, candidate),
                    None => dag::quote_exact_out(pools, &plan.allocation, funds),
                }
            },
            &plan.context,
            &plan.plan_hash,
            Some(&plan.allocation.input_budget),
        ),
    };
    let candidate = candidate.ok_or_else(|| err("EXECUTION_SHARED_DAG_UNAVAILABLE"))?;
    let candidate_hash = hash(&(dag::CANDIDATE_VERSION, plan_hash, &candidate))?;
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
    // execute(bool,address,address,address,uint256,uint256,uint256,(address,address,uint256,uint256)[])
    let mut bytes = vec![0x6d, 0xce, 0x4f, 0xca];
    bytes.extend(small(usize::from(exact_out)));
    bytes.extend(addr_word(&context.recipient)?);
    bytes.extend(addr_word(&context.sell_token)?);
    bytes.extend(addr_word(&context.buy_token)?);
    bytes.extend(max_sell_amount.to_be_bytes()?);
    bytes.extend(min_buy_amount.to_be_bytes()?);
    bytes.extend(Amount((context.deadline_ms / 1000).into()).to_be_bytes()?);
    bytes.extend(small(8 * 32));
    bytes.extend(small(candidate.steps.len()));
    let by_pool = pools
        .iter()
        .map(|pool| (pool.pool_id.as_str(), pool))
        .collect::<BTreeMap<_, _>>();
    let mut intermediate_tokens = BTreeSet::new();
    let mut step_pools = Vec::with_capacity(candidate.steps.len());
    for step in &candidate.steps {
        let [edge] = step.edges.as_slice() else {
            return Err(err("EXECUTION_PATH_MISMATCH"));
        };
        let pool = by_pool
            .get(edge.pool_id.as_str())
            .ok_or_else(|| err("EXECUTION_PATH_MISMATCH"))?;
        let from = if edge.zero_for_one {
            &pool.token0
        } else {
            &pool.token1
        };
        let terminal = edge.to == context.buy_token;
        if !terminal {
            intermediate_tokens.insert(edge.to.clone());
        }
        bytes.extend(addr_word(from)?);
        bytes.extend(addr_word(&edge.to)?);
        bytes.extend(step.amount_in.to_be_bytes()?);
        bytes.extend(if exact_out || !terminal {
            step.amount_out.to_be_bytes()?
        } else {
            [0; 32]
        });
        step_pools.push(vec![edge.pool_id.clone()]);
    }
    let intermediate_tokens = intermediate_tokens.into_iter().collect::<Vec<_>>();
    let transaction = transaction(context, &executor.target, &bytes);
    let binding_hash = hash(&(
        "xone-bound-shared-v2-dag/1",
        &candidate_hash,
        executor,
        &pool_state_hash,
        &transaction,
        &step_pools,
        &intermediate_tokens,
    ))?;
    Ok(BoundSharedDag {
        basis_plan: plan.clone(),
        committed_candidate: committed.cloned(),
        executor: executor.clone(),
        transaction,
        step_pools,
        intermediate_tokens,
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
    bound: &BoundSharedDag,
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
