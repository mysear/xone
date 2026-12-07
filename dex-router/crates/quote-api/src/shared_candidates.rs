use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use xone_domain::{err, Pool, Result};
use xone_execution_plan::{exact_out::ExactOutPlan, Plan};
use xone_optimizer::{exact_out::ExactOutAllocation, shared_v2, Allocation};
use xone_routing::Funds;

#[derive(Clone, Copy)]
enum Flow {
    Suffix,
    Prefix,
    Dag,
}

const FLOWS: [Flow; 3] = [Flow::Suffix, Flow::Prefix, Flow::Dag];

struct Candidate<P> {
    quote: shared_v2::SharedFlowQuote,
    basis_hash: String,
    alternate_basis: Option<Arc<P>>,
}

pub(super) struct SharedCandidates<P> {
    entries: [Option<Candidate<P>>; FLOWS.len()],
}

impl<P> SharedCandidates<P> {
    pub(super) fn publish(self, quality: &mut Value) -> Result<BTreeMap<String, Arc<P>>> {
        let mut bases = BTreeMap::new();
        for (flow, candidate) in FLOWS.into_iter().zip(self.entries) {
            let Some(Candidate {
                quote,
                basis_hash,
                alternate_basis,
            }) = candidate
            else {
                continue;
            };
            let (field, evidence) = match flow {
                Flow::Suffix => (
                    "sharedSuffix",
                    super::shared_suffix_evidence(&basis_hash, quote)?,
                ),
                Flow::Prefix => (
                    "sharedPrefix",
                    super::shared_prefix_evidence(&basis_hash, quote)?,
                ),
                Flow::Dag => ("sharedDag", super::shared_dag_evidence(&basis_hash, quote)?),
            };
            if let Some(basis) = alternate_basis {
                let hash = evidence["candidateHash"]
                    .as_str()
                    .ok_or_else(|| err("EXECUTION_SHARED_CANDIDATE_HASH"))?;
                bases.insert(hash.to_owned(), basis);
            }
            quality[field] = evidence;
        }
        Ok(bases)
    }
}

fn collect<P, A>(
    selected: (&A, &str),
    alternatives: &[A],
    can_continue: &impl Fn() -> bool,
    replay: impl Fn(Flow, &A) -> Option<shared_v2::SharedFlowQuote>,
    build: impl Fn(&A) -> Result<Option<(String, P)>>,
    exact_out: bool,
) -> Result<SharedCandidates<P>> {
    let replay_all = |allocation: &A| {
        FLOWS.map(|flow| {
            if !can_continue() {
                return None;
            }
            let candidate = replay(flow, allocation);
            // The execution binder replays the whole local search. Keep only
            // complete comparisons whose result can be reproduced there.
            if can_continue() {
                candidate
            } else {
                None
            }
        })
    };
    let mut entries = replay_all(selected.0).map(|quote| {
        quote.map(|quote| Candidate {
            quote,
            basis_hash: selected.1.to_owned(),
            alternate_basis: None,
        })
    });
    for allocation in alternatives {
        if !can_continue() {
            break;
        }
        let Some((basis_hash, basis)) = build(allocation)? else {
            continue;
        };
        if basis_hash == selected.1 {
            continue;
        }
        let proposals = replay_all(allocation);
        let improves = |proposal: &shared_v2::SharedFlowQuote, current: &Candidate<P>| {
            if exact_out {
                proposal.sell_amount < current.quote.sell_amount
            } else {
                proposal.buy_amount > current.quote.buy_amount
            }
        };
        let better: [bool; FLOWS.len()] = std::array::from_fn(|index| {
            proposals[index].as_ref().is_some_and(|quote| {
                entries[index]
                    .as_ref()
                    .is_none_or(|old| improves(quote, old))
            })
        });
        if !better.contains(&true) {
            continue;
        }
        let basis = Arc::new(basis);
        for ((entry, proposal), replace) in entries.iter_mut().zip(proposals).zip(better) {
            if replace {
                *entry = proposal.map(|quote| Candidate {
                    quote,
                    basis_hash: basis_hash.clone(),
                    alternate_basis: Some(basis.clone()),
                });
            }
        }
    }
    Ok(SharedCandidates { entries })
}

pub(super) fn exact_in(
    pools: &[Pool],
    plan: &Plan,
    alternatives: &[Allocation],
    can_continue: &impl Fn() -> bool,
) -> Result<SharedCandidates<Plan>> {
    collect(
        (&plan.allocation, &plan.plan_hash),
        alternatives,
        can_continue,
        |flow, allocation| match flow {
            Flow::Suffix => shared_v2::quote_suffix_with_budget(pools, allocation, can_continue),
            Flow::Prefix => shared_v2::quote_prefix_with_budget(pools, allocation, can_continue),
            Flow::Dag => {
                shared_v2::dag::quote_exact_in_with_budget(pools, allocation, can_continue)
            }
        },
        |allocation| {
            super::admit_quote_plan(xone_execution_plan::build(
                &plan.context,
                allocation,
                &plan.snapshot,
                &plan.economic_policy_hash,
            ))
            .map(|basis| basis.map(|basis| (basis.plan_hash.clone(), basis)))
        },
        false,
    )
}

pub(super) fn exact_out(
    pools: &[Pool],
    plan: &ExactOutPlan,
    alternatives: &[ExactOutAllocation],
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> Result<SharedCandidates<ExactOutPlan>> {
    collect(
        (&plan.allocation, &plan.plan_hash),
        alternatives,
        can_continue,
        |flow, allocation| match flow {
            Flow::Suffix => shared_v2::quote_suffix_exact_out_with_budget(
                pools,
                allocation,
                funds,
                can_continue,
            ),
            Flow::Prefix => shared_v2::quote_prefix_exact_out_with_budget(
                pools,
                allocation,
                funds,
                can_continue,
            ),
            Flow::Dag => {
                shared_v2::dag::quote_exact_out_with_budget(pools, allocation, funds, can_continue)
            }
        },
        |allocation| {
            super::admit_quote_plan(xone_execution_plan::exact_out::build(
                &plan.context,
                allocation,
                &plan.snapshot,
                &plan.economic_policy_hash,
            ))
            .map(|basis| basis.map(|basis| (basis.plan_hash.clone(), basis)))
        },
        true,
    )
}
