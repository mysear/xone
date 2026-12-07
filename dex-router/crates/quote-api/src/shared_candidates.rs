use serde_json::Value;
use std::{collections::BTreeMap, sync::Arc};
use xone_domain::{err, Pool, Result};
use xone_execution_plan::{exact_out::ExactOutPlan, Plan};
use xone_optimizer::{exact_out::ExactOutAllocation, shared_v2, Allocation};
use xone_routing::Funds;

#[derive(Clone, Copy)]
pub(super) enum Flow {
    Suffix,
    Prefix,
    Dag,
}

pub(super) const FLOWS: [Flow; 3] = [Flow::Suffix, Flow::Prefix, Flow::Dag];

impl Flow {
    pub(super) fn quality_field(self) -> &'static str {
        match self {
            Self::Suffix => "sharedSuffix",
            Self::Prefix => "sharedPrefix",
            Self::Dag => "sharedDag",
        }
    }
}

pub(super) fn find_evidence<'a>(quality: &'a Value, field: &str, hash: &str) -> Option<&'a Value> {
    let primary = &quality[field];
    if primary["candidateHash"].as_str() == Some(hash) {
        return Some(primary);
    }
    quality["sharedExecutionCandidates"]
        .as_array()?
        .iter()
        .find(|candidate| {
            candidate["flow"] == field && candidate["candidateHash"].as_str() == Some(hash)
        })
}

struct Candidate<P> {
    quote: shared_v2::SharedFlowQuote,
    basis_hash: String,
    alternate_basis: Option<Arc<P>>,
}

pub(super) struct SharedCandidates<P> {
    entries: [Vec<Candidate<P>>; FLOWS.len()],
}

impl<P> SharedCandidates<P> {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.iter().all(Vec::is_empty)
    }

    pub(super) fn publish(self, quality: &mut Value) -> Result<BTreeMap<String, Arc<P>>> {
        let mut bases = BTreeMap::new();
        let mut alternatives = Vec::new();
        for (flow, candidates) in FLOWS.into_iter().zip(self.entries) {
            let field = flow.quality_field();
            let mut seen = std::collections::BTreeSet::new();
            for (
                index,
                Candidate {
                    quote,
                    basis_hash,
                    alternate_basis,
                },
            ) in candidates.into_iter().enumerate()
            {
                let mut evidence = match flow {
                    Flow::Suffix => super::shared_suffix_evidence(&basis_hash, quote)?,
                    Flow::Prefix => super::shared_prefix_evidence(&basis_hash, quote)?,
                    Flow::Dag => super::shared_dag_evidence(&basis_hash, quote)?,
                };
                // Within one template, equal committed steps produce the same
                // execution for this request even if their ordered bases differ.
                if !seen.insert(xone_domain::hash(&evidence["candidate"])?) {
                    continue;
                }
                if let Some(basis) = alternate_basis {
                    let hash = evidence["candidateHash"]
                        .as_str()
                        .ok_or_else(|| err("EXECUTION_SHARED_CANDIDATE_HASH"))?;
                    bases.insert(hash.to_owned(), basis);
                }
                if index == 0 {
                    quality[field] = evidence;
                } else {
                    evidence["flow"] = field.into();
                    evidence["executionSupported"] = Value::Null;
                    alternatives.push(evidence);
                }
            }
        }
        if !alternatives.is_empty() {
            quality["sharedExecutionCandidates"] = alternatives.into();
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
        quote
            .into_iter()
            .map(|quote| Candidate {
                quote,
                basis_hash: selected.1.to_owned(),
                alternate_basis: None,
            })
            .collect::<Vec<_>>()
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
        if proposals.iter().all(Option::is_none) {
            continue;
        }
        let basis = Arc::new(basis);
        for (entry, proposal) in entries.iter_mut().zip(proposals) {
            if let Some(quote) = proposal {
                entry.push(Candidate {
                    quote,
                    basis_hash: basis_hash.clone(),
                    alternate_basis: Some(basis.clone()),
                });
            }
        }
    }
    for candidates in &mut entries {
        candidates.sort_by(|left, right| {
            if exact_out {
                left.quote.sell_amount.cmp(&right.quote.sell_amount)
            } else {
                right.quote.buy_amount.cmp(&left.quote.buy_amount)
            }
        });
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
            super::admit_quote_plan(xone_execution_plan::exact_out::build_shared_basis(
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
