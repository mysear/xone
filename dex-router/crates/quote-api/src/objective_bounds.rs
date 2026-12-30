use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::atomic::{AtomicBool, Ordering},
    time::Instant,
};
use xone_domain::{hash, v2_swap, Amount, Result};
use xone_optimizer::{
    constant_product_bound::{
        Bound, GraphBoundEvaluation, GraphBoundUnavailable, Objective, PoolIndex, BOUND_MISMATCH,
    },
    exact_out::ExactOutAllocation,
    Allocation, OptimizationLimits,
};
use xone_routing::{Budget, Edge, SearchControl};
use xone_state_replica::QuoteView;

fn signed_amount_difference(left: &Amount, right: &Amount) -> String {
    if left.0 >= right.0 {
        (&left.0 - &right.0).to_string()
    } else {
        format!("-{}", &right.0 - &left.0)
    }
}

fn single_route_baseline(
    objective: &str,
    edges: &[Edge],
    sell: &Amount,
    buy: &Amount,
    raw_improvement: String,
    evaluations: usize,
    retained_paths: usize,
) -> Value {
    json!({
        "scope": "EVALUATED_FEASIBLE_SINGLE_ROUTES_ON_QUOTE_SNAPSHOT",
        "objective": objective,
        "pools": edges.iter().map(|edge| &edge.pool_id).collect::<Vec<_>>(),
        "requiredSellAmount": sell,
        "grossBuyAmount": buy,
        "selectedRawImprovement": raw_improvement,
        "evaluatedPaths": evaluations,
        "retainedPaths": retained_paths,
    })
}

pub(super) fn exact_in_baseline(
    baseline: &Allocation,
    selected_output: &Amount,
    evaluations: usize,
    retained_paths: usize,
) -> Option<Value> {
    let [route] = baseline.routes.as_slice() else {
        return None;
    };
    Some(single_route_baseline(
        "MAXIMUM_GROSS_BUY_AMOUNT",
        &route.path.edges,
        &baseline.sell_amount,
        &baseline.gross_buy_amount,
        signed_amount_difference(selected_output, &baseline.gross_buy_amount),
        evaluations,
        retained_paths,
    ))
}

pub(super) fn exact_out_baseline(
    baseline: &ExactOutAllocation,
    selected_input: &Amount,
    evaluations: usize,
    retained_paths: usize,
) -> Option<Value> {
    let [route] = baseline.routes.as_slice() else {
        return None;
    };
    Some(single_route_baseline(
        "MINIMUM_REQUIRED_SELL_AMOUNT",
        &route.edges,
        &baseline.required_input,
        baseline.gross_output(),
        signed_amount_difference(&baseline.required_input, selected_input),
        evaluations,
        retained_paths,
    ))
}

pub(super) struct QuoteBounds {
    allocation_scope: Value,
    retained_paths: Option<Value>,
    retained_pool_state_hash: Option<String>,
    retained: Option<Bound>,
    retained_mismatch: bool,
    graph: Option<GraphBoundEvaluation>,
    stopped_at_bound: bool,
    allocation_limit_hit: bool,
    single_route_evaluations: usize,
    unattempted_single_routes: usize,
    independent_grid_evaluations: usize,
    off_grid_evaluations: usize,
    off_grid_pending: usize,
    selected_outside_grid: bool,
}

pub(super) struct AllocationBounds<'a> {
    pub(super) funds: Option<xone_routing::Funds<'a>>,
    pub(super) deadline_hit: bool,
    pub(super) allocation_limit_hit: bool,
    pub(super) attained: Option<Bound>,
    pub(super) single_route_evaluations: usize,
    pub(super) independent_grid_evaluations: usize,
    pub(super) off_grid_evaluations: usize,
    pub(super) off_grid_pending: usize,
    pub(super) selected_outside_grid: bool,
}

pub(super) fn retained_candidate_paths<'a>(
    ordinary: impl IntoIterator<Item = &'a [Edge]>,
    deferred: &'a [(usize, Vec<Edge>)],
) -> (Vec<&'a [Edge]>, usize) {
    let mut paths = ordinary.into_iter().collect::<Vec<_>>();
    let ordinary_count = paths.len();
    for (_, path) in deferred {
        if !paths.iter().any(|existing| *existing == path.as_slice()) {
            paths.push(path.as_slice());
        }
    }
    let deferred_count = paths.len() - ordinary_count;
    (paths, deferred_count)
}

pub(super) struct BoundSearch<'a> {
    budget: Budget,
    control: SearchControl<'a>,
    graph_truncated: bool,
    excluded_pools: Option<&'a BTreeMap<String, String>>,
}

impl<'a> BoundSearch<'a> {
    pub(super) fn new(
        budget: Budget,
        cancel: &'a AtomicBool,
        evidence_deadline: Instant,
        graph_truncated: bool,
    ) -> Self {
        Self {
            budget,
            control: SearchControl {
                cancel,
                deadline: evidence_deadline,
            },
            graph_truncated,
            excluded_pools: None,
        }
    }

    pub(super) fn with_excluded_pools(mut self, excluded: &'a BTreeMap<String, String>) -> Self {
        self.excluded_pools = Some(excluded);
        self
    }
}

impl QuoteBounds {
    pub(super) fn publish(self, quality: &mut Value) {
        for key in [
            "gridParts",
            "maxSplits",
            "maxOffGridSplits",
            "maxEvaluations",
            "eachCandidateAtMostOnce",
            "gridPlanCountLowerBound",
            "gridPlanCountExact",
        ] {
            quality["allocationSearch"][key] = self.allocation_scope[key].clone();
        }
        quality["retainedAllocationScope"] = self.allocation_scope;
        if let Some(paths) = self.retained_paths {
            quality["retainedAllocationPaths"] = paths;
        }
        if let Some(hash) = self.retained_pool_state_hash {
            quality["retainedAllocationV2PoolStateSha256"] = json!(hash);
        }
        if let Some(bound) = self.retained {
            quality["objectiveBound"] = json!(bound);
        } else if self.retained_mismatch {
            quality["objectiveBoundUnavailable"] = json!(GraphBoundUnavailable::AmountMismatch);
        }
        match self.graph {
            Some(GraphBoundEvaluation::Available(bound)) => {
                quality["graphObjectiveBound"] = json!(bound);
            }
            Some(GraphBoundEvaluation::Unavailable(reason, scan)) => {
                quality["graphObjectiveBoundUnavailable"] = json!(reason);
                quality["graphObjectiveBoundScan"] = json!(scan);
            }
            None => {}
        }
        if self.stopped_at_bound {
            quality["allocationSearch"]["stoppedAtAmountBound"] = true.into();
        }
        let allocation = &mut quality["allocationSearch"];
        allocation["allocationLimitHit"] = self.allocation_limit_hit.into();
        allocation["singleRouteEvaluations"] = self.single_route_evaluations.into();
        allocation["unattemptedSingleRoutes"] = self.unattempted_single_routes.into();
        allocation["independentGridEvaluations"] = self.independent_grid_evaluations.into();
        if let Some(total) = allocation["evaluations"].as_u64() {
            allocation["gridRefinementEvaluations"] = total
                .saturating_sub(self.single_route_evaluations as u64)
                .saturating_sub(self.off_grid_evaluations as u64)
                .into();
        }
        if self.off_grid_pending > 0 {
            quality["allocationSearch"]["offGridPending"] = self.off_grid_pending.into();
        }
        if self.off_grid_evaluations > 0 {
            quality["allocationSearch"]["offGridEvaluations"] = self.off_grid_evaluations.into();
            quality["allocationSearch"]["selectedOutsideGrid"] = self.selected_outside_grid.into();
        }
    }
}

pub(super) fn evaluate<'a>(
    view: &QuoteView,
    endpoints: (&str, &str),
    paths: impl IntoIterator<Item = &'a [Edge]>,
    ordinary_path_count: usize,
    objective: Objective<'_>,
    search: BoundSearch<'_>,
    allocation: AllocationBounds<'_>,
    limits: OptimizationLimits,
) -> Result<QuoteBounds> {
    let paths = paths.into_iter().collect::<Vec<_>>();
    let amount = match &objective {
        Objective::ExactIn { input, .. } => *input,
        Objective::ExactOut { output, .. } => *output,
    };
    let parts = limits.distinct_parts(amount);
    let ordinary_path_count = ordinary_path_count.min(paths.len());
    let ordinary_paths = &paths[..ordinary_path_count];
    let funded = allocation.funds.is_some();
    let (plan_count, exact_count, max_off_grid_splits) = match &objective {
        Objective::ExactIn { .. } => {
            let split_paths = ordinary_paths.iter().filter(|edges| {
                !funded || !edges.iter().any(|edge| edge.protocol == xone_domain::trident::PROFILE)
            }).count();
            let (count, _) = xone_optimizer::ordered_grid_plan_count(split_paths, amount, limits);
            let count = count.saturating_add(ordinary_paths.len() - split_paths)
                .min(limits.max_evaluations.saturating_add(1));
            let splits = limits.off_grid_split_limit(amount, split_paths).max(usize::from(!ordinary_paths.is_empty()));
            (count, count <= limits.max_evaluations, splits)
        }
        Objective::ExactOut { .. } => xone_optimizer::exact_out::ordered_grid_scope_with_funds(
            &view.pools,
            ordinary_paths.iter().copied(),
            amount,
            limits,
            funded,
        ),
    };
    let retained_pool_state_hash = if paths.len() <= 16
        && paths.iter().flat_map(|path| path.iter()).all(|edge| {
            matches!(
                edge.protocol.as_str(),
                "uniswap-v2" | v2_swap::PROFILE | "pancake-v1" | "pancake-v2" | "sushiswap-v2"
            )
        })
    {
        let ids: std::collections::BTreeSet<_> = paths
            .iter()
            .flat_map(|path| path.iter().map(|edge| edge.pool_id.as_str()))
            .collect();
        let mut pools: Vec<_> = view
            .pools
            .iter()
            .filter(|pool| ids.contains(pool.pool_id.as_str()))
            .collect();
        pools.sort_unstable_by(|a, b| a.pool_id.cmp(&b.pool_id));
        let rows: Vec<_> = pools
            .iter()
            .map(|pool| {
                (
                    &pool.pool_id,
                    &pool.chain_key,
                    &pool.protocol,
                    &pool.token0,
                    &pool.token1,
                    &pool.reserve0,
                    &pool.reserve1,
                    pool.fee_numerator,
                    pool.fee_denominator,
                    &pool.adapter_version,
                    &pool.token_behavior,
                )
            })
            .collect();
        if pools
            .iter()
            .any(|pool| pool.protocol == v2_swap::PROFILE || pool.has_pancake_v2_swap())
        {
            Some(hash(&("xone-retained-v2-pool-state/2", pools))?)
        } else {
            Some(hash(&("xone-retained-v2-pool-state/1", rows))?)
        }
    } else {
        None
    };
    let deferred_path_count = paths.len() - ordinary_paths.len();
    let mut allocation_scope = json!({
            "version": 1,
            "pathOrderSha256": hash(&("xone-retained-path-order/1", &paths))?,
            "pathCount": paths.len(),
            "gridParts": parts,
            "maxSplits": max_off_grid_splits.min(parts),
            "maxOffGridSplits": max_off_grid_splits,
            "maxEvaluations": limits.max_evaluations,
            "rounding": "CUMULATIVE_FLOOR_ATOMIC_UNITS",
            "eachCandidateAtMostOnce": true,
            "gridPlanCountLowerBound": plan_count,
            "gridPlanCountExact": exact_count,
        });
    if deferred_path_count > 0 {
        allocation_scope["deferredPathCount"] = json!(deferred_path_count);
    }
    let mut bounds = QuoteBounds {
        allocation_scope,
        retained_paths: (paths.len() <= 16).then(|| json!(paths)),
        retained_pool_state_hash,
        stopped_at_bound: allocation.attained.is_some(),
        allocation_limit_hit: allocation.allocation_limit_hit,
        single_route_evaluations: allocation.single_route_evaluations,
        unattempted_single_routes: ordinary_paths.len().saturating_sub(allocation.single_route_evaluations),
        independent_grid_evaluations: allocation.independent_grid_evaluations,
        off_grid_evaluations: allocation.off_grid_evaluations,
        off_grid_pending: allocation.off_grid_pending,
        selected_outside_grid: allocation.selected_outside_grid,
        retained: (deferred_path_count == 0).then_some(allocation.attained).flatten(),
        retained_mismatch: false,
        graph: None,
    };
    let budget_reason = || {
        if allocation.deadline_hit
            || search.control.cancel.load(Ordering::Relaxed)
            || Instant::now() >= search.control.deadline
        {
            Some(GraphBoundUnavailable::Interrupted)
        } else if xone_protocol_math::work_budget::check_traversal_budget().is_err() {
            Some(GraphBoundUnavailable::TraversalLimit)
        } else {
            None
        }
    };
    let skipped_graph = |reason| {
        search
            .graph_truncated
            .then(|| GraphBoundEvaluation::not_started(search.budget, reason))
    };
    if let Some(reason) = budget_reason() {
        bounds.graph = skipped_graph(reason);
        return Ok(bounds);
    }
    let Some(index) = PoolIndex::new(&view.pools) else {
        bounds.graph = skipped_graph(GraphBoundUnavailable::ModelUnavailable);
        return Ok(bounds);
    };
    // A deferred path is only valid after an ordered replay has changed shared
    // pool state.  The independent retained-path bound cannot model that
    // ordering, so publishing it would produce an AMOUNT_MISMATCH claim.  Keep
    // the bound unavailable without recording a mismatch in this case.
    if bounds.retained.is_none() && deferred_path_count == 0 {
        let retained = if let Some(funds) = allocation.funds {
            index.evaluate_funded_controlled(&paths, objective, funds, &search.control)
        } else {
            index.evaluate_controlled(paths, objective, &search.control)
        };
        match retained {
            Err(error) if error.0 == BOUND_MISMATCH => bounds.retained_mismatch = true,
            result => bounds.retained = result?,
        }
    }
    if search.graph_truncated {
        bounds.graph = Some(if let Some(reason) = budget_reason() {
            GraphBoundEvaluation::not_started(search.budget, reason)
        } else {
            let graph = &view.graph;
            let excluded = search.excluded_pools.unwrap_or(&graph.excluded_pools);
            index.evaluate_graph_with_funds(
                (graph, excluded),
                endpoints,
                search.budget,
                search.control,
                objective,
                allocation.funds,
            )?
        });
    }
    Ok(bounds)
}
