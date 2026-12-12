use serde_json::Value;
use std::{cell::Cell, collections::BTreeMap, sync::Arc, time::Instant};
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
    pub(super) deadline_hit: bool,
}

struct EvidenceBudget<'a> {
    cutoff: Instant,
    now: &'a dyn Fn() -> Instant,
    available: &'a dyn Fn() -> bool,
}

impl<P> SharedCandidates<P> {
    pub(super) fn is_empty(&self) -> bool {
        self.entries.iter().all(Vec::is_empty)
    }

    pub(super) fn publish(self, quality: &mut Value) -> Result<BTreeMap<String, Arc<P>>> {
        // An individual template may run out of time while later templates
        // still finish. Preserve those results without hiding the truncation.
        quality["sharedRefinementDeadlineHit"] = self.deadline_hit.into();
        if self.deadline_hit {
            quality["budgetExhausted"] = true.into();
        }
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
    budget: EvidenceBudget<'_>,
    replay: impl Fn(Flow, &A, &dyn Fn() -> bool) -> Option<shared_v2::SharedFlowQuote>,
    build: impl Fn(&A) -> Result<Option<(String, P)>>,
    exact_out: bool,
) -> Result<SharedCandidates<P>> {
    let deadline_hit = Cell::new(false);
    let time_left = |cutoff| {
        if (budget.now)() >= cutoff {
            deadline_hit.set(true);
            false
        } else {
            (budget.available)()
        }
    };
    let replay_all = |allocation: &A, reserved_shares: usize| {
        std::array::from_fn(|index| {
            if !time_left(budget.cutoff) {
                return None;
            }
            let start = (budget.now)();
            let remaining = budget.cutoff.saturating_duration_since(start);
            let shares = FLOWS.len() - index + reserved_shares;
            let attempt_cutoff = (start + remaining / shares as u32).min(budget.cutoff);
            replay(FLOWS[index], allocation, &|| time_left(attempt_cutoff))
        })
    };
    // Give the selected basis priority while reserving one share for the
    // entire alternative group. Unused time then follows the remaining work.
    let mut entries = replay_all(selected.0, usize::from(!alternatives.is_empty())).map(|quote| {
        quote
            .into_iter()
            .map(|quote| Candidate {
                quote,
                basis_hash: selected.1.to_owned(),
                alternate_basis: None,
            })
            .collect::<Vec<_>>()
    });
    for (index, allocation) in alternatives.iter().enumerate() {
        if !time_left(budget.cutoff) {
            break;
        }
        let Some((basis_hash, basis)) = build(allocation)? else {
            continue;
        };
        if basis_hash == selected.1 {
            continue;
        }
        let reserved_shares = (alternatives.len() - index - 1) * FLOWS.len();
        let proposals: [_; FLOWS.len()] = replay_all(allocation, reserved_shares);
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
    Ok(SharedCandidates { entries, deadline_hit: deadline_hit.get() })
}

pub(super) fn exact_in(
    pools: &[Pool],
    plan: &Plan,
    alternatives: &[Allocation],
    cutoff: Instant,
    can_continue: &impl Fn() -> bool,
) -> Result<SharedCandidates<Plan>> {
    collect(
        (&plan.allocation, &plan.plan_hash),
        alternatives,
        EvidenceBudget { cutoff, now: &Instant::now, available: can_continue },
        |flow, allocation, within_budget| {
            let check = || within_budget();
            match flow {
                Flow::Suffix => shared_v2::quote_suffix_with_budget(pools, allocation, &check),
                Flow::Prefix => shared_v2::quote_prefix_with_budget(pools, allocation, &check),
                Flow::Dag => shared_v2::dag::quote_exact_in_with_budget(pools, allocation, &check),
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
    cutoff: Instant,
    can_continue: &impl Fn() -> bool,
) -> Result<SharedCandidates<ExactOutPlan>> {
    collect(
        (&plan.allocation, &plan.plan_hash),
        alternatives,
        EvidenceBudget { cutoff, now: &Instant::now, available: can_continue },
        |flow, allocation, within_budget| {
            let check = || within_budget();
            match flow {
                Flow::Suffix => shared_v2::quote_suffix_exact_out_with_budget(pools, allocation, funds, &check),
                Flow::Prefix => shared_v2::quote_prefix_exact_out_with_budget(pools, allocation, funds, &check),
                Flow::Dag => shared_v2::dag::quote_exact_out_with_budget(pools, allocation, funds, &check),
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

#[test]
fn slow_shared_refinement_leaves_time_for_other_templates_and_bases() {
    use std::{cell::RefCell, time::Duration};
    use xone_domain::Amount;

    let start = Instant::now();
    let clock = Cell::new(start);
    let cutoff = start + Duration::from_millis(120);
    let attempts = RefCell::new(Vec::new());
    let selected = 0;
    let alternatives = [1, 2];
    let result = collect(
        (&selected, "primary"),
        &alternatives,
        EvidenceBudget { cutoff, now: &|| clock.get(), available: &|| true },
        |flow, &basis, can_continue| {
            assert!(can_continue());
            attempts.borrow_mut().push((flow.quality_field(), basis));
            if (basis == 0 || basis == 1) && matches!(flow, Flow::Suffix) {
                while can_continue() {
                    clock.set(clock.get() + Duration::from_millis(1));
                }
                if basis == 0 {
                    assert_eq!(clock.get() - start, Duration::from_millis(30));
                }
            }
            // These amounts represent completed replays, including the
            // incumbent retained by a search whose refinement stopped.
            Some(shared_v2::SharedFlowQuote {
                sell_amount: "10".parse::<Amount>().unwrap(),
                buy_amount: (10 + basis).to_string().parse().unwrap(),
                steps: Vec::new(),
            })
        },
        |basis| Ok(Some((format!("basis-{basis}"), *basis))),
        false,
    ).unwrap();

    assert!(result.deadline_hit);
    assert_eq!(attempts.into_inner(), [
        ("sharedSuffix", 0), ("sharedPrefix", 0), ("sharedDag", 0),
        ("sharedSuffix", 1), ("sharedPrefix", 1), ("sharedDag", 1),
        ("sharedSuffix", 2), ("sharedPrefix", 2), ("sharedDag", 2),
    ]);
    for candidates in &result.entries {
        assert_eq!(candidates.len(), 3);
        assert_eq!(candidates[0].basis_hash, "basis-2");
        assert_eq!(candidates[2].basis_hash, "primary");
    }
    let mut quality = serde_json::json!({"budgetExhausted": false});
    result.publish(&mut quality).unwrap();
    assert_eq!(quality["sharedRefinementDeadlineHit"], true);
    assert_eq!(quality["budgetExhausted"], true);
    assert_eq!(quality["sharedSuffix"]["basisPlanHash"], "basis-2");

    let complete = SharedCandidates::<()> {
        entries: std::array::from_fn(|_| Vec::new()),
        deadline_hit: false,
    };
    complete.publish(&mut quality).unwrap();
    assert_eq!(quality["sharedRefinementDeadlineHit"], false);
    assert_eq!(quality["budgetExhausted"], true);
}
