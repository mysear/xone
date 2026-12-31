use crate::reserve_curve_bound::{self, Curve, Quantity};
use num_bigint::BigUint;
use num_traits::{One, ToPrimitive, Zero};
use serde::Serialize;
use std::{
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    sync::atomic::Ordering,
    time::Instant,
};
use xone_domain::{
    err, infinity_bin, lfj, managed_v2_bpt_state, managed_v2_circuit_state, managed_v2_schedule,
    managed_v2_state, meteora, orca, pancake_bsc_lm, pancake_lm, pump, pump_amm, raydium,
    raydium_clmm, slipstream_context, v2_swap, Amount, Pool, Result,
};
use xone_routing::{Budget, Edge, Graph, SearchControl};

#[derive(Clone, Copy)]
pub enum Objective<'a> {
    ExactIn {
        input: &'a Amount,
        selected_output: &'a Amount,
    },
    ExactOut {
        output: &'a Amount,
        selected_input: &'a Amount,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Bound {
    scope: &'static str,
    objective: &'static str,
    candidate_paths: usize,
    limit_atoms: String,
    gap_atoms: String,
    #[serde(skip)]
    strict_delivery: bool,
}

impl Bound {
    pub(super) fn is_tight(&self) -> bool {
        self.gap_atoms == "0"
    }

    pub(super) fn has_strict_delivery(&self) -> bool {
        self.strict_delivery
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphBound {
    #[serde(flatten)]
    bound: Bound,
    #[serde(flatten)]
    scan: GraphBoundScan,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GraphBoundScan {
    max_hops: usize,
    examined_edges: usize,
    max_examined_edges: usize,
    enumerated_paths: usize,
    max_enumerated_paths: usize,
}

impl GraphBoundScan {
    fn new(budget: Budget) -> Self {
        let limit = budget.max_expansions.min(128);
        Self {
            max_hops: budget.max_hops,
            examined_edges: 0,
            max_examined_edges: limit,
            enumerated_paths: 0,
            max_enumerated_paths: limit,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum GraphBoundUnavailable {
    Interrupted,
    ScanLimit,
    TraversalLimit,
    NoPath,
    ModelUnavailable,
    AmountMismatch,
}

pub const BOUND_MISMATCH: &str = "CONSTANT_PRODUCT_BOUND_MISMATCH";

pub enum GraphBoundEvaluation {
    Available(GraphBound),
    Unavailable(GraphBoundUnavailable, GraphBoundScan),
}

impl GraphBoundEvaluation {
    pub fn not_started(budget: Budget, reason: GraphBoundUnavailable) -> Self {
        Self::Unavailable(reason, GraphBoundScan::new(budget))
    }
}

pub struct PoolIndex<'a> {
    by_id: BTreeMap<&'a str, &'a Pool>,
}

impl<'a> PoolIndex<'a> {
    pub fn new(pools: &'a [Pool]) -> Option<Self> {
        let by_id: BTreeMap<_, _> = pools.iter().map(|p| (p.pool_id.as_str(), p)).collect();
        (by_id.len() == pools.len()).then_some(Self { by_id })
    }

    pub(super) fn pools_by_id(&self) -> &BTreeMap<&'a str, &'a Pool> {
        &self.by_id
    }

    pub fn evaluate<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path [Edge]>,
        objective: Objective<'_>,
    ) -> Result<Option<Bound>> {
        self.evaluate_while(paths, objective, || true)
    }

    pub fn evaluate_controlled<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path [Edge]>,
        objective: Objective<'_>,
        control: &SearchControl<'_>,
    ) -> Result<Option<Bound>> {
        self.evaluate_while(paths, objective, || !interrupted(control))
    }

    /// A funded allocation containing Trident consists of one full-size route.
    /// Replay those routes independently and bound the other allocations with
    /// the usual reserve curves. A failed replay leaves the certificate open.
    pub fn evaluate_funded_controlled(
        &self,
        paths: &[&[Edge]],
        objective: Objective<'_>,
        funds: xone_routing::Funds<'_>,
        control: &SearchControl<'_>,
    ) -> Result<Option<Bound>> {
        self.evaluate_funded_paths(paths, objective, funds, control, Coverage::Retained)
    }

    fn evaluate_funded_paths(
        &self,
        paths: &[&[Edge]],
        objective: Objective<'_>,
        funds: xone_routing::Funds<'_>,
        control: &SearchControl<'_>,
        coverage: Coverage,
    ) -> Result<Option<Bound>> {
        let (mut trident, ordinary): (Vec<_>, Vec<_>) = paths.iter().copied().partition(|path| {
            path.iter()
                .any(|edge| edge.protocol == xone_domain::trident::PROFILE)
        });
        if trident.is_empty() {
            return evaluate_index(&self.by_id, ordinary, objective, coverage, || {
                !interrupted(control)
            });
        }
        if interrupted(control) {
            return Ok(None);
        }
        let state: BTreeMap<String, Pool> = self
            .by_id
            .iter()
            .map(|(id, pool)| ((*id).into(), (**pool).clone()))
            .collect();
        if matches!(coverage, Coverage::Graph) {
            trident.retain(|path| {
                !matches!(
                    xone_routing::validate_funded_trident_path(&state, path, funds),
                    Err(error) if error.0 == "TRIDENT_EXECUTION_PATH"
                )
            });
            if trident.is_empty() {
                return evaluate_index(&self.by_id, ordinary, objective, coverage, || {
                    !interrupted(control)
                });
            }
        }
        let candidate_paths = trident.len() + ordinary.len();
        let zero = Amount::zero();
        let maximum = Amount((BigUint::one() << 256usize) - BigUint::one());
        let (kind, selected, mut limit) = match objective {
            Objective::ExactIn {
                input,
                selected_output,
            } => {
                let replay = xone_routing::ExactInSnapshot::new(&state, Some(funds))?;
                let mut best = BigUint::zero();
                for path in trident {
                    if interrupted(control) {
                        return Ok(None);
                    }
                    let Ok(amount) = replay.quote(path, input) else {
                        return Ok(None);
                    };
                    best = best.max(amount.0);
                }
                ("GROSS_OUTPUT_UPPER_BOUND", selected_output, best)
            }
            Objective::ExactOut {
                output,
                selected_input,
            } => {
                let replay = xone_routing::exact_out::ExactOutSnapshot::new(&state, Some(funds))?;
                let mut best = maximum.0.clone();
                for path in trident {
                    if interrupted(control) {
                        return Ok(None);
                    }
                    let Ok(quote) = replay.quote(path, output) else {
                        return Ok(None);
                    };
                    best = best.min(quote.amount_in.0);
                }
                ("REQUIRED_INPUT_LOWER_BOUND", selected_input, best)
            }
        };
        let exact_out = matches!(objective, Objective::ExactOut { .. });
        if !ordinary.is_empty() {
            let neutral = match objective {
                Objective::ExactIn { input, .. } => Objective::ExactIn {
                    input,
                    selected_output: &zero,
                },
                Objective::ExactOut { output, .. } => Objective::ExactOut {
                    output,
                    selected_input: &maximum,
                },
            };
            let ordinary_bound = match self.evaluate_controlled(ordinary, neutral, control) {
                Err(error) if error.0 == BOUND_MISMATCH => return Ok(None),
                result => result?,
            };
            let Some(bound) = ordinary_bound else {
                return Ok(None);
            };
            let other = bound
                .limit_atoms
                .parse::<BigUint>()
                .map_err(|_| err(BOUND_MISMATCH))?;
            limit = if exact_out {
                limit.min(other)
            } else {
                limit.max(other)
            };
        }
        if interrupted(control) {
            return Ok(None);
        }
        let gap = if exact_out && limit <= selected.0 {
            &selected.0 - &limit
        } else if !exact_out && limit >= selected.0 {
            &limit - &selected.0
        } else {
            return Err(err(BOUND_MISMATCH));
        };
        Ok(Some(Bound {
            scope: match coverage {
                Coverage::Retained => "RETAINED_FUNDED_PATHS_WITH_EXCLUSIVE_TRIDENT_SETTLEMENT",
                Coverage::Graph => "ALL_FUNDED_SIMPLE_PATHS_WITH_EXCLUSIVE_TRIDENT_SETTLEMENT",
            },
            objective: kind,
            candidate_paths,
            limit_atoms: limit.to_string(),
            gap_atoms: gap.to_string(),
            strict_delivery: false,
        }))
    }

    pub(super) fn evaluate_while<'path>(
        &self,
        paths: impl IntoIterator<Item = &'path [Edge]>,
        objective: Objective<'_>,
        can_continue: impl Fn() -> bool,
    ) -> Result<Option<Bound>> {
        evaluate_index(
            &self.by_id,
            paths,
            objective,
            Coverage::Retained,
            can_continue,
        )
    }

    /// Enumerate simple paths independently of the amount-specific search. The
    /// certificate is optional: incomplete traversal, unsupported paths, and
    /// conflicting use of the same physical pool suppress it.
    pub fn evaluate_graph(
        &self,
        graph: &Graph,
        endpoints: (&str, &str),
        budget: Budget,
        control: SearchControl<'_>,
        objective: Objective<'_>,
    ) -> Result<Option<GraphBound>> {
        Ok(
            match self.evaluate_graph_with_status(graph, endpoints, budget, control, objective)? {
                GraphBoundEvaluation::Available(bound) => Some(bound),
                GraphBoundEvaluation::Unavailable(..) => None,
            },
        )
    }

    pub fn evaluate_graph_with_status(
        &self,
        graph: &Graph,
        endpoints: (&str, &str),
        budget: Budget,
        control: SearchControl<'_>,
        objective: Objective<'_>,
    ) -> Result<GraphBoundEvaluation> {
        self.evaluate_graph_with_funds(
            (graph, &graph.excluded_pools),
            endpoints,
            budget,
            control,
            objective,
            None,
        )
    }

    pub fn evaluate_graph_with_funds(
        &self,
        (graph, excluded_pools): (&Graph, &BTreeMap<String, String>),
        endpoints: (&str, &str),
        budget: Budget,
        control: SearchControl<'_>,
        objective: Objective<'_>,
        funds: Option<xone_routing::Funds<'_>>,
    ) -> Result<GraphBoundEvaluation> {
        use GraphBoundEvaluation::{Available, Unavailable};
        use GraphBoundUnavailable::{Interrupted, ModelUnavailable, NoPath, ScanLimit};
        let mut usage = GraphBoundScan::new(budget);
        let (sell, buy) = endpoints;
        let mut scan = SimplePaths {
            graph,
            excluded_pools,
            buy,
            examined_edges: 0,
            max_examined_edges: usage.max_examined_edges,
            max_enumerated_paths: usage.max_enumerated_paths,
            control,
            paths: Vec::new(),
        };
        let complete = sell == buy
            || budget.max_hops == 0
            || scan.visit(sell, budget.max_hops, &mut vec![sell], &mut Vec::new());
        usage.examined_edges = scan.examined_edges;
        usage.enumerated_paths = scan.paths.len();
        if scan.interrupted() {
            return Ok(Unavailable(Interrupted, usage));
        }
        if !complete {
            return Ok(Unavailable(ScanLimit, usage));
        }
        if scan.paths.is_empty() {
            return Ok(Unavailable(NoPath, usage));
        }
        let bound = if let Some(funds) = funds {
            let paths: Vec<_> = scan.paths.iter().map(Vec::as_slice).collect();
            self.evaluate_funded_paths(&paths, objective, funds, &scan.control, Coverage::Graph)
        } else {
            evaluate_index(
                &self.by_id,
                scan.paths.iter().map(Vec::as_slice),
                objective,
                Coverage::Graph,
                || !scan.interrupted(),
            )
        };
        if scan.interrupted() {
            return Ok(Unavailable(Interrupted, usage));
        }
        let bound = match bound {
            Err(error) if error.0 == BOUND_MISMATCH => {
                return Ok(Unavailable(GraphBoundUnavailable::AmountMismatch, usage));
            }
            result => result?,
        };
        let Some(bound) = bound else {
            return Ok(Unavailable(ModelUnavailable, usage));
        };
        Ok(Available(GraphBound { bound, scan: usage }))
    }
}

struct SimplePaths<'a> {
    graph: &'a Graph,
    excluded_pools: &'a BTreeMap<String, String>,
    buy: &'a str,
    examined_edges: usize,
    max_examined_edges: usize,
    max_enumerated_paths: usize,
    control: SearchControl<'a>,
    paths: Vec<Vec<Edge>>,
}

impl<'a> SimplePaths<'a> {
    fn interrupted(&self) -> bool {
        interrupted(&self.control)
    }

    fn examine_edge(&mut self) -> bool {
        if self.examined_edges == self.max_examined_edges || self.interrupted() {
            return false;
        }
        self.examined_edges += 1;
        true
    }

    fn record_path<'edge>(&mut self, edges: impl Iterator<Item = &'edge Edge>) -> bool {
        // Parallel edges can produce more paths than edge reads. Bound both.
        if self.paths.len() == self.max_enumerated_paths || self.interrupted() {
            return false;
        }
        self.paths.push(edges.cloned().collect());
        true
    }

    fn visit_two_hops_from_target(
        &mut self,
        from: &str,
        tokens: &[&str],
        prefix: &[&Edge],
    ) -> bool {
        let graph = self.graph;
        let mut previous_middle = None;
        let mut first_edges = Vec::new();
        for (middle, last) in graph.incoming_edges(self.buy) {
            if !self.examine_edge() {
                return false;
            }
            if self.excluded_pools.contains_key(&last.pool_id)
                || prefix.iter().any(|edge| edge.pool_id == last.pool_id)
            {
                continue;
            }
            if middle == from {
                if !self.record_path(prefix.iter().copied().chain([last])) {
                    return false;
                }
            } else if middle != self.buy && !tokens.contains(&middle) {
                if previous_middle != Some(middle) {
                    previous_middle = Some(middle);
                    first_edges.clear();
                    for first in graph.edges_between(from, middle) {
                        if !self.examine_edge() {
                            return false;
                        }
                        if !self.excluded_pools.contains_key(&first.pool_id)
                            && prefix.iter().all(|edge| edge.pool_id != first.pool_id)
                        {
                            first_edges.push(first);
                        }
                    }
                }
                for &first in &first_edges {
                    if first.pool_id != last.pool_id
                        && !self.record_path(prefix.iter().copied().chain([first, last]))
                    {
                        return false;
                    }
                }
            }
        }
        true
    }

    fn visit(
        &mut self,
        from: &'a str,
        remaining_hops: usize,
        tokens: &mut Vec<&'a str>,
        prefix: &mut Vec<&'a Edge>,
    ) -> bool {
        if remaining_hops == 1 {
            for edge in self.graph.edges_between(from, self.buy) {
                if !self.examine_edge() {
                    return false;
                }
                if !self.excluded_pools.contains_key(&edge.pool_id)
                    && prefix.iter().all(|prior| prior.pool_id != edge.pool_id)
                    && !self.record_path(prefix.iter().copied().chain([edge]))
                {
                    return false;
                }
            }
            return true;
        }
        if remaining_hops == 2
            && self
                .graph
                .adjacency
                .get(from)
                .is_some_and(|edges| self.graph.incoming_edges(self.buy).len() < edges.len())
        {
            return self.visit_two_hops_from_target(from, tokens, prefix);
        }
        for edge in self
            .graph
            .adjacency
            .get(from)
            .into_iter()
            .flat_map(|edges| edges.iter())
        {
            if !self.examine_edge() {
                return false;
            }
            if self.excluded_pools.contains_key(&edge.pool_id)
                || tokens.contains(&edge.to.as_str())
                || prefix.iter().any(|p| p.pool_id == edge.pool_id)
            {
                continue;
            }
            prefix.push(edge);
            if edge.to == self.buy {
                if !self.record_path(prefix.iter().copied()) {
                    return false;
                }
            } else {
                tokens.push(&edge.to);
                if !self.visit(&edge.to, remaining_hops - 1, tokens, prefix) {
                    return false;
                }
                tokens.pop();
            }
            prefix.pop();
        }
        true
    }
}

fn interrupted(control: &SearchControl<'_>) -> bool {
    control.cancel.load(Ordering::Relaxed) || Instant::now() >= control.deadline
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Scope {
    StandardUniswapV2,
    WithReserveV2,
    WithPancakeV2,
    WithSupportedV2,
    WithVolatilePools,
    WithRaydiumCpmm,
    WithConcentratedPools,
    WithPancakeLm,
    WithSlipstream,
    WithLfj,
    WithInfinityBin,
    WithSingletonCl,
    WithOrcaWhirlpool,
    WithRaydiumClmm,
    WithMeteoraDlmm,
    WithPumpSwap,
    WithPumpCurve,
    WithWeightedTwoToken,
    WithWeightedMulti,
    WithManagedSnapshot,
    WithManagedV2Regular,
    WithManagedV2Bpt,
}

impl Scope {
    fn has_reserve_curve(self) -> bool {
        matches!(
            self,
            Self::StandardUniswapV2
                | Self::WithReserveV2
                | Self::WithPancakeV2
                | Self::WithSupportedV2
                | Self::WithVolatilePools
                | Self::WithRaydiumCpmm
        )
    }
}

struct PathRates {
    output: BigUint,
    input: BigUint,
    best_index: usize,
    scope: Scope,
    v2_v3_only: bool,
    effective_input_reserve: Option<BigUint>,
    curves: Vec<Curve>,
}

#[derive(Clone, Copy)]
enum Coverage {
    Retained,
    Graph,
}

/// Bound allocations across retained paths, including off-grid splits. Each
/// admitted rate bounds execution from above, including after prior swaps in
/// the same direction. All paths quote the same pair of endpoint tokens.
pub fn evaluate<'a>(
    pools: &[Pool],
    paths: impl IntoIterator<Item = &'a [Edge]>,
    objective: Objective<'_>,
) -> Result<Option<Bound>> {
    let Some(index) = PoolIndex::new(pools) else {
        return Ok(None);
    };
    index.evaluate(paths, objective)
}

impl PoolIndex<'_> {
    pub(super) fn split_edge_uses_reserves(&self, edge: &Edge) -> Option<bool> {
        let pool = self.by_id.get(edge.pool_id.as_str())?;
        if pool.protocol != edge.protocol || pool.token_behavior != "standard" {
            return None;
        }
        let (_, _, scope) = step_rate(pool, edge)?;
        Some(scope.has_reserve_curve() || supports_v3_reserve_curve(pool))
    }

    pub(super) fn split_step_curve(
        &self,
        edge: &Edge,
        can_continue: impl Fn() -> bool,
    ) -> Option<Curve> {
        let pool = self.by_id.get(edge.pool_id.as_str())?;
        let (output, input, scope) = step_rate(pool, edge)?;
        step_curve(pool, edge, output, input, scope, can_continue)
    }

    /// Two neighboring first-fill quantities for each execution order.
    /// Only a common segment on the specified side needs a change of units.
    pub(super) fn shared_branch_starts(
        &self,
        branches: [&[Edge]; 2],
        specified_segment: Option<&[Edge]>,
        amount: &Amount,
        quantity: Quantity,
        can_continue: impl Fn() -> bool,
    ) -> Option<[[BigUint; 2]; 2]> {
        let rates = max_path_rate(&self.by_id, branches, &can_continue)?;
        let [left, right] = rates.curves.as_slice() else {
            return None;
        };
        let shared = match specified_segment {
            Some(segment) => Some(max_path_rate(&self.by_id, [segment], &can_continue)?.curves.pop()?),
            None => None,
        };
        shared_curve_starts(left, right, shared.as_ref(), amount, quantity, can_continue)
    }

    pub(super) fn reserve_split_proposals<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a [Edge]>,
        amount: &Amount,
        quantity: Quantity,
        max_splits: usize,
        can_continue: impl Fn() -> bool,
    ) -> Vec<Vec<(usize, BigUint)>> {
        let Some(rates) = max_path_rate(&self.by_id, paths, &can_continue) else {
            return Vec::new();
        };
        reserve_curve_bound::split_proposals(
            &rates.curves,
            (&rates.output, &rates.input),
            &amount.0,
            quantity,
            max_splits,
            can_continue,
        )
    }
}

/// Convert both branch allocations to first fills in the requested units.
/// The second route must still replay against the first route's pool updates.
pub(super) fn shared_curve_starts(
    left: &Curve,
    right: &Curve,
    shared: Option<&Curve>,
    amount: &Amount,
    quantity: Quantity,
    can_continue: impl Fn() -> bool,
) -> Option<[[BigUint; 2]; 2]> {
    let total = match shared {
        Some(curve) => Amount::checked(curve.branch_total(&amount.0, quantity)?).ok()?,
        None => amount.clone(),
    };
    if total.0 <= BigUint::one() {
        return None;
    }
    let (x, exact) = reserve_curve_bound::equal_marginal_split(
        left, right, &total.0, quantity, can_continue,
    )?;
    let y = total.0 - &x;
    let Some(shared) = shared else {
        return Some([[x.clone(), y.clone()], [x + 1u8, y - 1u8]]);
    };
    // Each order starts with untouched reserves. At a fractional
    // crossing, total - floor(left) rounds the right branch UP.
    // Floor both first fills before mapping through the shared curve.
    let right_first = if exact { y } else { y - 1u8 };
    let a = shared.first_fill(&x, quantity)?;
    let b = shared.first_fill(&right_first, quantity)?;
    Some([[a.clone(), b.clone()], [a + 1u8, b + 1u8]])
}

fn evaluate_index<'a>(
    pools: &BTreeMap<&str, &Pool>,
    paths: impl IntoIterator<Item = &'a [Edge]>,
    objective: Objective<'_>,
    coverage: Coverage,
    can_continue: impl Fn() -> bool,
) -> Result<Option<Bound>> {
    let mut first_hops = Vec::new();
    let Some(rates) = max_path_rate(
        pools,
        paths.into_iter().inspect(|path| {
            if matches!(objective, Objective::ExactOut { .. }) {
                first_hops.extend(path.first());
            }
        }),
        &can_continue,
    ) else {
        return Ok(None);
    };
    let PathRates {
        output: output_rate,
        input: input_rate,
        best_index,
        scope,
        v2_v3_only,
        effective_input_reserve,
        curves,
    } = rates;
    let candidate_paths = curves.len();
    if !can_continue() {
        return Ok(None);
    }
    let (kind, limit, gap) = match objective {
        Objective::ExactIn {
            input,
            selected_output,
        } => {
            let mut limit = if let Some(reserve) = effective_input_reserve {
                // Jensen's inequality with weights Ki / sum(Ki), after
                // relaxing every path to the best initial rate in the set.
                (&input.0 * &output_rate * &reserve) / (&input_rate * (&reserve + &input.0))
            } else {
                (&input.0 * &output_rate) / &input_rate
            };
            if let Some(tighter) = reserve_curve_bound::output_upper(
                &curves,
                (&output_rate, &input_rate),
                &input.0,
                &can_continue,
            ) {
                limit = limit.min(tighter);
            }
            if limit < selected_output.0 {
                return Err(err(BOUND_MISMATCH));
            }
            let gap = &limit - &selected_output.0;
            ("GROSS_OUTPUT_UPPER_BOUND", limit, gap)
        }
        Objective::ExactOut {
            output,
            selected_input,
        } => {
            let scaled_output = &output.0 * &input_rate;
            let (numerator, denominator) = if let Some(reserve) = effective_input_reserve {
                let output_capacity = &output_rate * &reserve;
                if scaled_output >= output_capacity {
                    return Err(err(BOUND_MISMATCH));
                }
                let denominator = output_capacity - &scaled_output;
                (scaled_output * reserve, denominator)
            } else {
                (scaled_output, output_rate.clone())
            };
            let mut limit = (numerator + &denominator - BigUint::one()) / denominator;
            if let Some(tighter) = reserve_curve_bound::input_lower(
                &curves,
                (&output_rate, &input_rate),
                &output.0,
                &selected_input.0,
                &can_continue,
            ) {
                limit = limit.max(tighter);
            }
            if scope <= Scope::WithSupportedV2
                && limit <= selected_input.0
                && excludes_first_hop_input(
                    pools,
                    &first_hops,
                    &curves,
                    best_index,
                    &limit,
                    &output.0,
                    &can_continue,
                )
            {
                limit += 1u8;
            }
            if limit > selected_input.0 {
                return Err(err(BOUND_MISMATCH));
            }
            let gap = &selected_input.0 - &limit;
            ("REQUIRED_INPUT_LOWER_BOUND", limit, gap)
        }
    };
    if !can_continue() {
        return Ok(None);
    }
    let strict_delivery = matches!(
        scope,
        Scope::StandardUniswapV2
            | Scope::WithReserveV2
            | Scope::WithPancakeV2
            | Scope::WithSupportedV2
    );
    let scope = match coverage {
        Coverage::Graph if v2_v3_only && scope == Scope::WithConcentratedPools => {
            "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_V3_GRAPH"
        }
        Coverage::Graph if scope <= Scope::WithSupportedV2 => {
            "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_GRAPH"
        }
        Coverage::Graph => "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_GRAPH",
        Coverage::Retained => match scope {
            Scope::StandardUniswapV2 => "RETAINED_STANDARD_V2_PATHS_AT_SNAPSHOT",
            Scope::WithReserveV2 => {
                "RETAINED_SUPPORTED_UNISWAP_V2_AND_SUSHISWAP_V2_PATHS_AT_SNAPSHOT"
            }
            Scope::WithPancakeV2 => "RETAINED_STANDARD_UNISWAP_V2_AND_PANCAKE_V2_PATHS_AT_SNAPSHOT",
            Scope::WithSupportedV2 => "RETAINED_SUPPORTED_V2_PATHS_AT_SNAPSHOT",
            Scope::WithVolatilePools => "RETAINED_SUPPORTED_CONSTANT_PRODUCT_PATHS_AT_SNAPSHOT",
            Scope::WithRaydiumCpmm => "RETAINED_SUPPORTED_PATHS_INCLUDING_RAYDIUM_CPMM_AT_SNAPSHOT",
            Scope::WithConcentratedPools => "RETAINED_SUPPORTED_V2_AND_V3_PATHS_AT_SNAPSHOT",
            Scope::WithPancakeLm => "RETAINED_SUPPORTED_PATHS_INCLUDING_PANCAKE_LM_AT_SNAPSHOT",
            Scope::WithSlipstream => "RETAINED_SUPPORTED_PATHS_INCLUDING_SLIPSTREAM_AT_SNAPSHOT",
            Scope::WithLfj => "RETAINED_SUPPORTED_PATHS_INCLUDING_LFJ_AT_SNAPSHOT",
            Scope::WithInfinityBin => "RETAINED_SUPPORTED_PATHS_INCLUDING_INFINITY_BIN_AT_SNAPSHOT",
            Scope::WithSingletonCl => "RETAINED_SUPPORTED_PATHS_INCLUDING_SINGLETON_CL_AT_SNAPSHOT",
            Scope::WithOrcaWhirlpool => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_ORCA_WHIRLPOOL_AT_SNAPSHOT"
            }
            Scope::WithRaydiumClmm => "RETAINED_SUPPORTED_PATHS_INCLUDING_RAYDIUM_CLMM_AT_SNAPSHOT",
            Scope::WithMeteoraDlmm => "RETAINED_SUPPORTED_PATHS_INCLUDING_METEORA_DLMM_AT_SNAPSHOT",
            Scope::WithPumpSwap => "RETAINED_SUPPORTED_PATHS_INCLUDING_PUMP_SWAP_AT_SNAPSHOT",
            Scope::WithPumpCurve => "RETAINED_SUPPORTED_PATHS_INCLUDING_PUMP_CURVE_AT_SNAPSHOT",
            Scope::WithWeightedTwoToken => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_WEIGHTED_TWO_TOKEN_AT_SNAPSHOT"
            }
            Scope::WithWeightedMulti => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_WEIGHTED_MULTI_AT_SNAPSHOT"
            }
            Scope::WithManagedSnapshot => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_MANAGED_SNAPSHOT_AT_SNAPSHOT"
            }
            Scope::WithManagedV2Regular => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_MANAGED_V2_REGULAR_AT_SNAPSHOT"
            }
            Scope::WithManagedV2Bpt => {
                "RETAINED_SUPPORTED_PATHS_INCLUDING_MANAGED_V2_BPT_AT_SNAPSHOT"
            }
        },
    };
    Ok(Some(Bound {
        scope,
        objective: kind,
        candidate_paths,
        limit_atoms: limit.to_string(),
        gap_atoms: gap.to_string(),
        strict_delivery,
    }))
}

// The continuous path envelope relaxes rounding between hops. Rule out its
// integer lower endpoint only if neither kind of V2 allocation can reach
// the target there. No selected quote amount is assumed to be feasible.
fn excludes_first_hop_input(
    pools: &BTreeMap<&str, &Pool>,
    first_hops: &[&Edge],
    curves: &[Curve],
    best_index: usize,
    input: &BigUint,
    target: &BigUint,
    can_continue: impl Fn() -> bool,
) -> bool {
    if input.is_zero() || !can_continue() {
        return false;
    }
    let first = first_hops[best_index];
    let best = &curves[best_index];
    let Some((output_rate, input_rate, _)) = pools
        .get(first.pool_id.as_str())
        .and_then(|pool| step_rate(pool, first))
    else {
        return false;
    };
    if input_rate.is_zero() || output_rate.is_zero() {
        return false;
    }
    // All input through this first pool, even with repeated fills or a
    // merged prefix, yields at most this many whole intermediate atoms.
    // The best suffix slope is the best full slope divided by the first.
    let intermediate = input * &output_rate / &input_rate;
    let scaled_target = target * &best.input;
    if intermediate * &best.output * input_rate >= &scaled_target * output_rate {
        return false;
    }
    // Otherwise at least one input atom takes another first hop. Price all
    // other atoms at the best slope and check every alternative, including
    // ties, without rounding their rational rates.
    let rest = (input - 1u8) * &best.output;
    if rest >= scaled_target {
        return false;
    }
    let missing = scaled_target - rest;
    first_hops.iter().zip(curves).all(|(edge, curve)| {
        can_continue()
            && (edge.pool_id == first.pool_id
                || &missing * &curve.input > &curve.output * &best.input)
    })
}

fn max_path_rate<'a>(
    by_id: &BTreeMap<&str, &Pool>,
    paths: impl IntoIterator<Item = &'a [Edge]>,
    can_continue: impl Fn() -> bool,
) -> Option<PathRates> {
    let mut rates: BTreeMap<&str, (&Edge, Curve, Scope)> = BTreeMap::new();
    let mut best: Option<(BigUint, BigUint, usize)> = None;
    let mut scope = Scope::StandardUniswapV2;
    let mut effective_input_reserve = Some(BigUint::zero());
    let mut curves = Vec::new();
    for path in paths {
        if !can_continue() || path.is_empty() {
            return None;
        }
        let mut used = BTreeSet::new();
        let (mut output_rate, mut input_rate) = (BigUint::one(), BigUint::one());
        let mut curvature = BigUint::zero();
        for edge in path {
            if !can_continue() {
                return None;
            }
            let pool = by_id.get(edge.pool_id.as_str())?;
            if pool.protocol != edge.protocol
                || pool.token_behavior != "standard"
                || !used.insert(edge.pool_id.as_str())
            {
                return None;
            }
            let (prior_edge, step, edge_scope) =
                match rates.entry(edge.pool_id.as_str()) {
                    Entry::Occupied(rate) => {
                        // Exiting can increase underlying balance per BPT
                        // when fees or rounding retain assets. Its initial
                        // slope is valid for a single fill in the allocation.
                        let (_, _, prior_scope) = rate.get();
                        if *prior_scope == Scope::WithManagedV2Bpt
                            && edge.from_token.as_deref() == Some(pool.pool_id.as_str())
                        {
                            return None;
                        }
                        rate.into_mut()
                    }
                    Entry::Vacant(rate) => {
                        let (output, input, scope) = step_rate(pool, edge)?;
                        let step = step_curve(pool, edge, output, input, scope, &can_continue)?;
                        rate.insert((edge, step, scope))
                    }
                };
            if *prior_edge != edge {
                return None;
            }
            // Compose a*x/(b+c*x) with A*x/(B+C*x). A linear hop
            // has c=0 and keeps the preceding path's curvature.
            curvature = &step.input * curvature + &step.curvature * &output_rate;
            output_rate *= &step.output;
            input_rate *= &step.input;
            scope = scope.max(*edge_scope);
        }
        if curvature.is_zero() {
            // A completely linear path has no finite effective reserve.
            effective_input_reserve = None;
        } else if let Some(reserve) = &mut effective_input_reserve {
            // Rounding B/C up relaxes this path's finite-size curve.
            *reserve += (&input_rate + &curvature - BigUint::one()) / &curvature;
        }
        curves.push(Curve {
            output: output_rate.clone(),
            input: input_rate.clone(),
            curvature,
        });
        if best
            .as_ref()
            .is_none_or(|(out, input, _)| &output_rate * input > out * &input_rate)
        {
            best = Some((output_rate, input_rate, curves.len() - 1));
        }
    }
    if scope == Scope::WithPancakeV2
        && rates
            .values()
            .any(|(_, _, edge_scope)| *edge_scope == Scope::WithReserveV2)
    {
        scope = Scope::WithSupportedV2;
    }
    best.map(|(output, input, best_index)| PathRates {
        output,
        input,
        best_index,
        scope,
        v2_v3_only: rates.values().all(|(_, _, scope)| {
            *scope <= Scope::WithSupportedV2 || *scope == Scope::WithConcentratedPools
        }),
        effective_input_reserve,
        curves,
    })
}

fn supports_v3_reserve_curve(pool: &Pool) -> bool {
    matches!(pool.protocol.as_str(), "uniswap-v3" | "pancake-v3")
}

fn step_curve(
    pool: &Pool,
    edge: &Edge,
    mut output: BigUint,
    mut input: BigUint,
    scope: Scope,
    can_continue: impl Fn() -> bool,
) -> Option<Curve> {
    let curvature = if scope == Scope::WithRaydiumCpmm {
        // The validated SPL profiles use net vault reserves. Creator fees
        // reduce either curve input or user output, never both. Relaxing
        // their ceiling and the swap's floor bounds both quote directions.
        // For shared fills the input reserve grows by at least the net
        // input (LP fees stay in the vault), while the output reserve loses
        // the full pre-creator output. Coalescing therefore stays optimistic.
        let state = pool.raydium_cpmm.as_ref()?;
        let creator = if state.creator_fee_enabled {
            state.creator_fee_rate
        } else {
            0
        };
        let charge_input = match state.creator_fee_on {
            0 => true,
            1 => edge.zero_for_one,
            2 => !edge.zero_for_one,
            _ => return None,
        };
        let (input_fee, output_fee) = if charge_input {
            (creator, 0)
        } else {
            (0, creator)
        };
        let d = pool.fee_denominator;
        let f = d.checked_sub(pool.fee_numerator)?.checked_sub(input_fee)?;
        let g = d.checked_sub(output_fee)?;
        // The creator program divides by the combined rate when charging
        // the input. Its legacy predecessor permits zero trade fees.
        if f == 0 || g == 0 || (charge_input && f == d && pool.protocol == raydium::PROFILE) {
            return None;
        }
        // A*x/(B+C*x) = Y*(g/D)*(f*x)/(X*D+f*x).
        output *= f * g;
        input *= d * d;
        BigUint::from(d * f)
    } else if scope.has_reserve_curve() {
        // Coalescing same-direction fills at the original reserves relaxes
        // fees retained in the input reserve and per-fill integer rounding.
        match scope {
            Scope::StandardUniswapV2 => 997u64,
            Scope::WithVolatilePools => 1,
            _ => pool.fee_denominator - pool.fee_numerator,
        }
        .into()
    } else if let Some((price, liquidity)) =
        v3_liquidity_ceiling(pool, edge.zero_for_one, can_continue)
    {
        // Constant maximal liquidity from the starting sqrt price makes
        // the price move slowest. This is a relaxation even after earlier
        // fills in the same direction or zero-liquidity tick traversal.
        // In X96 units, multiply the linear coefficients by liquidity and
        // add Q96 * sqrtPriceX96 * feeFactor as the input curvature.
        output *= liquidity;
        input *= liquidity;
        (price << 96usize) * (pool.fee_denominator - pool.fee_numerator)
    } else {
        BigUint::zero()
    };
    Some(Curve {
        output,
        input,
        curvature,
    })
}

fn v3_liquidity_ceiling(
    pool: &Pool,
    zero_for_one: bool,
    can_continue: impl Fn() -> bool,
) -> Option<(&BigUint, u128)> {
    if !supports_v3_reserve_curve(pool) || !can_continue() {
        return None;
    }
    let state = pool.v3.as_ref()?;
    // The bitmap, tick rows and their net changes must describe the entire
    // captured window. Executable quotes cannot cross beyond that window.
    state.validate().ok()?;
    let mut active = state.liquidity.0.to_u128()?;
    let mut ceiling = active;
    let boundary = state.ticks.partition_point(|row| row.tick <= state.tick);
    let (left, right) = state.ticks.split_at(boundary);
    let ticks = left
        .iter()
        .rev()
        .filter(|_| zero_for_one)
        .chain(right.iter().filter(|_| !zero_for_one));
    for tick in ticks {
        if !can_continue() {
            return None;
        }
        let net = xone_domain::v3::parse_liquidity_net(&tick.liquidity_net).ok()?;
        let change = net.unsigned_abs();
        active = if (net < 0) ^ zero_for_one {
            active.checked_sub(change)?
        } else {
            active.checked_add(change)?
        };
        ceiling = ceiling.max(active);
    }
    (ceiling != 0).then_some((&state.sqrt_price_x96.0, ceiling))
}

fn step_rate(pool: &Pool, edge: &Edge) -> Option<(BigUint, BigUint, Scope)> {
    let zero_for_one = edge.zero_for_one;
    let concentrated = match pool.protocol.as_str() {
        "uniswap-v3" | "pancake-v3" | "aerodrome-slipstream" => {
            Some((pool.v3.as_ref()?, Scope::WithConcentratedPools))
        }
        pancake_lm::PROFILE => Some((&pool.pancake_lm.as_ref()?.core, Scope::WithPancakeLm)),
        pancake_bsc_lm::PROFILE => Some((
            &pool.pancake_bsc_lm.as_ref()?.ledger.core,
            Scope::WithPancakeLm,
        )),
        slipstream_context::PROFILE => Some((
            &pool.slipstream_context.as_ref()?.core,
            Scope::WithSlipstream,
        )),
        _ => None,
    };
    if let Some((core, scope)) = concentrated {
        let (fee_factor, fee_denominator) = if scope == Scope::WithSlipstream {
            // The undiscounted rate bounds every nonnegative dynamic fee.
            (1, 1)
        } else {
            if pool.fee_denominator != 1_000_000 {
                return None;
            }
            (1_000_000u64.checked_sub(pool.fee_numerator)?, 1_000_000u64)
        };
        if fee_factor == 0 {
            return None;
        }
        let (output, input) = concentrated_rate(&core.sqrt_price_x96, zero_for_one, 96)?;
        return Some((output * fee_factor, input * fee_denominator, scope));
    }
    let singleton = match pool.protocol.as_str() {
        "uniswap-v4" | "pancake-infinity-cl" => pool.singleton_cl.as_ref().map(|state| (state, true)),
        "uniswap-v4-advanced" | "pancake-infinity-cl-advanced" => pool
            .singleton_advanced
            .as_ref()
            .map(|state| (&state.snapshot, state.hook_model.is_empty())),
        _ => None,
    };
    if let Some((state, fixed_swap_fee)) = singleton {
        let (output, input) = concentrated_rate(&state.core.sqrt_price_x96, zero_for_one, 96)?;
        if !fixed_swap_fee {
            // The modeled hook can override the snapshot's LP fee. All of
            // its modeled charges are nonnegative, so keep the fee-free bound.
            return Some((output, input, Scope::WithSingletonCl));
        }
        let protocol_fee = if zero_for_one {
            state.protocol_fee0
        } else {
            state.protocol_fee1
        };
        let fee = xone_protocol_math::singleton::combined_swap_fee(state.lp_fee, protocol_fee)?;
        let factor = 1_000_000u64.checked_sub(fee)?;
        if factor == 0 {
            return None;
        }
        return Some((
            output * factor,
            input * 1_000_000u64,
            Scope::WithSingletonCl,
        ));
    }
    if orca::supports_swap_profile(&pool.protocol) {
        let state = pool.orca_whirlpool.as_ref()?;
        // Static, adaptive and token transfer fees all reduce the trader's rate.
        let (output, input) = concentrated_rate(&state.sqrt_price_x64, zero_for_one, 64)?;
        return Some((output, input, Scope::WithOrcaWhirlpool));
    }
    if raydium_clmm::supports_classic_profile(&pool.protocol) {
        let state = pool.raydium_clmm.as_ref()?;
        // Orders execute at a reached tick. The fixed-point price rounds down
        // in the forward direction and up before taking the reverse reciprocal.
        // Both order and LP fills stay below the starting fee-free rate.
        let (output, input) = concentrated_rate(&state.sqrt_price_x64, zero_for_one, 64)?;
        return Some((output, input, Scope::WithRaydiumClmm));
    }
    if pool.protocol == lfj::PROFILE {
        let state = pool.lfj.as_ref()?;
        let bins = state
            .bins
            .iter()
            .map(|bin| (bin.id, &bin.reserve0, &bin.reserve1));
        let active = lfj::field(&state.parameters, 232, 24) as u32;
        let (output, input) = bin_rate(bins, active, state.bin_step, zero_for_one)?;
        return Some((output, input, Scope::WithLfj));
    }
    if pool.protocol == infinity_bin::PROFILE {
        let state = pool.infinity_bin.as_ref()?;
        let bins = state
            .bins
            .iter()
            .chain(&state.detached_active)
            .map(|bin| (bin.id, &bin.reserve0, &bin.reserve1));
        let (output, input) = bin_rate(bins, state.active_id, state.bin_step, zero_for_one)?;
        return Some((output, input, Scope::WithInfinityBin));
    }
    if meteora::supports_profile(&pool.protocol) {
        let (output, input) = meteora_rate(pool.meteora.as_ref()?, zero_for_one)?;
        return Some((output, input, Scope::WithMeteoraDlmm));
    }
    if pump::supports_curve_profile(&pool.protocol) {
        pool.validate().ok()?;
        let curve = pool.pump.as_ref()?.data(&pool.pool_id, 166).ok()?;
        let token = meteora::u64_at(&curve, 8);
        let sol = meteora::u64_at(&curve, 16);
        if curve[48] != 0 || token == 0 || sol == 0 {
            return None;
        }
        // Settlement moves the virtual reserves monotonically in the trade
        // direction. The real vault caps and fees can only reduce the fill.
        let (output, input) = if zero_for_one {
            (sol, token)
        } else {
            (token, sol)
        };
        return Some((output.into(), input.into(), Scope::WithPumpCurve));
    }
    let weighted_multi_scope = match pool.protocol.as_str() {
        "balancer-v2-weighted-multi" => Some(Scope::WithWeightedMulti),
        "balancer-v2-managed-snapshot" => Some(Scope::WithManagedSnapshot),
        managed_v2_state::PROTOCOL
        | managed_v2_schedule::PROTOCOL
        | managed_v2_bpt_state::PROTOCOL
        | managed_v2_circuit_state::PROTOCOL => Some(Scope::WithManagedV2Regular),
        _ => None,
    };
    if let Some(scope) = weighted_multi_scope {
        pool.validate().ok()?;
        let state = pool.multi_asset.as_ref()?;
        let input = edge.from_token.as_ref()?;
        if input == &pool.pool_id || edge.to == pool.pool_id {
            let managed = state.managed_v2.as_ref()?;
            managed.bpt.as_ref()?;
            if input == &edge.to {
                return None;
            }
            let exit = input == &pool.pool_id;
            let underlying = if exit { &edge.to } else { input };
            let i = state
                .assets
                .iter()
                .position(|asset| &asset.token == underlying)?;
            // The source actual supply includes mintable AUM. The join
            // slope S*w/B decreases after each same-direction fill since
            // supply grows by at most S*w/B times the balance increase.
            let bpt = &managed.actual_supply.0 * &state.weights[i].0;
            let assets = &state.assets[i].balance.0 * pool.fee_denominator;
            if bpt.is_zero() || assets.is_zero() {
                return None;
            }
            return Some(if exit {
                (assets, bpt, Scope::WithManagedV2Bpt)
            } else {
                (bpt, assets, Scope::WithManagedV2Bpt)
            });
        }
        let source = state
            .assets
            .iter()
            .position(|asset| &asset.token == input)?;
        let target = state
            .assets
            .iter()
            .position(|asset| asset.token == edge.to)?;
        if source == target {
            return None;
        }
        let (output, input) = weighted_rate(
            pool,
            (&state.assets[source].balance, &state.weights[source]),
            (&state.assets[target].balance, &state.weights[target]),
        )?;
        return Some((output, input, scope));
    }

    if pool.reserve0.0.is_zero() || pool.reserve1.0.is_zero() {
        return None;
    }
    if pump_amm::supports_profile(&pool.protocol) {
        pool.validate().ok()?;
        let virtual_quote = pump_amm::virtual_quote(pool.pump.as_ref()?, pool).ok()?;
        // Fees and integer rounding reduce the executable rate. The boost
        // stays fixed as same-direction fills move the spendable reserves.
        let quote = &pool.reserve1.0 + virtual_quote;
        let base = pool.reserve0.0.clone();
        let (output, input) = if zero_for_one {
            (quote, base)
        } else {
            (base, quote)
        };
        return Some((output, input, Scope::WithPumpSwap));
    }
    if matches!(
        pool.protocol.as_str(),
        "balancer-v2-weighted2-equal" | "balancer-v2-weighted2-static"
    ) {
        pool.validate().ok()?;
        let state = pool.weighted.as_ref()?;
        let (input, output) = if zero_for_one {
            (
                (&pool.reserve0, &state.weight0),
                (&pool.reserve1, &state.weight1),
            )
        } else {
            (
                (&pool.reserve1, &state.weight1),
                (&pool.reserve0, &state.weight0),
            )
        };
        let (output, input) = weighted_rate(pool, input, output)?;
        return Some((output, input, Scope::WithWeightedTwoToken));
    }
    let (fee_factor, fee_denominator, scope) = match pool.protocol.as_str() {
        "uniswap-v2" | "sushiswap-v2" | "pancake-v1" | "pancake-v2" => {
            pool.validate().ok()?;
            if pool.v2.as_ref().and_then(|v| v.swap.as_ref()).is_some_and(|state|
                state.raw_balance0 != pool.reserve0 || state.raw_balance1 != pool.reserve1)
            {
                return None;
            }
            let scope = match pool.protocol.as_str() {
                "pancake-v1" => Scope::WithSupportedV2,
                "pancake-v2" => Scope::WithPancakeV2,
                _ => Scope::WithReserveV2,
            };
            (
                pool.fee_denominator - pool.fee_numerator,
                pool.fee_denominator,
                scope,
            )
        }
        v2_swap::PROFILE => {
            let state = pool.v2.as_ref()?.swap.as_ref()?;
            if state.raw_balance0 != pool.reserve0 || state.raw_balance1 != pool.reserve1 {
                return None;
            }
            (997, 1000, Scope::StandardUniswapV2)
        }
        "aerodrome-v2-volatile" | "velodrome-v2-volatile" => {
            pool.validate().ok()?;
            if pool.stable.as_ref()?.raw_balances()
                .is_some_and(|[raw0, raw1]| raw0 != &pool.reserve0 || raw1 != &pool.reserve1)
            {
                return None;
            }
            // Floor-rounded fees can vanish. Without excess raw balances,
            // each fill increases X by at most its gross input and preserves
            // X*Y or increases it. Thus even repeated same-direction fills
            // deliver at most Y*x/(X+x), or need at least X*y/(Y-y).
            (1, 1, Scope::WithVolatilePools)
        }
        raydium::PROFILE | raydium::LEGACY_PROFILE => {
            pool.validate().ok()?;
            // The published reserves exclude accrued fees. Further swaps
            // increase the input reserve and reduce the output reserve.
            (1, 1, Scope::WithRaydiumCpmm)
        }
        _ => return None,
    };
    let (reserve_in, reserve_out) = if zero_for_one {
        (&pool.reserve0, &pool.reserve1)
    } else {
        (&pool.reserve1, &pool.reserve0)
    };
    Some((
        &reserve_out.0 * fee_factor,
        &reserve_in.0 * fee_denominator,
        scope,
    ))
}

fn weighted_rate(
    pool: &Pool,
    (balance_in, weight_in): (&Amount, &Amount),
    (balance_out, weight_out): (&Amount, &Amount),
) -> Option<(BigUint, BigUint)> {
    if balance_in.0.is_zero() || balance_out.0.is_zero() {
        return None;
    }
    // Scaling factors cancel in raw units. The weighted invariant's slope
    // decreases in the swap direction. Rounding and input fees reduce the fill.
    Some((
        &balance_out.0 * &weight_in.0 * (pool.fee_denominator - pool.fee_numerator),
        &balance_in.0 * &weight_out.0 * pool.fee_denominator,
    ))
}

fn concentrated_rate(
    price: &Amount,
    zero_for_one: bool,
    fraction_bits: usize,
) -> Option<(BigUint, BigUint)> {
    if price.0.is_zero() {
        return None;
    }
    // Each price interval has the product of its two sqrt prices as its
    // unrounded output/input rate (or the reciprocal in the other direction).
    // Consecutive swaps in one direction move away from the starting rate.
    let price_squared = &price.0 * &price.0;
    let scale = BigUint::one() << (2 * fraction_bits);
    Some(if zero_for_one {
        (price_squared, scale)
    } else {
        (scale, price_squared)
    })
}

fn bin_rate<'a>(
    bins: impl Iterator<Item = (u32, &'a Amount, &'a Amount)>,
    active: u32,
    step: u32,
    zero_for_one: bool,
) -> Option<(BigUint, BigUint)> {
    let step = u16::try_from(step).ok()?;
    let mut best: Option<BigUint> = None;
    // A same-direction swap can only move the active bin farther along this
    // range, and it only removes output-side reserves. Take the best rounded
    // price over the reachable bins and omit the nonnegative swap fees.
    for (id, reserve0, reserve1) in bins {
        let usable = if zero_for_one {
            id <= active && !reserve1.0.is_zero()
        } else {
            id >= active && !reserve0.0.is_zero()
        };
        if usable {
            let price = xone_protocol_math::infinity_bin::price_from_id(id, step).ok()?;
            best = Some(match best {
                Some(previous) if zero_for_one => previous.max(price),
                Some(previous) => previous.min(price),
                None => price,
            });
        }
    }
    let price = best?;
    let scale = BigUint::one() << 128usize;
    Some(if zero_for_one {
        (price, scale)
    } else {
        (scale, price)
    })
}

fn meteora_rate(state: &meteora::MeteoraState, zero_for_one: bool) -> Option<(BigUint, BigUint)> {
    let pair = state.pair().ok()?;
    let active = i64::from(meteora::i32_at(&pair, 76));
    let mut best_price: Option<u128> = None;
    for array in &state.bin_arrays {
        let start = array.index.checked_mul(70)?;
        let raw = meteora::bytes(&array.data, meteora::ARRAY_SIZE).ok()?;
        for (offset, bin) in (0i64..70).zip(raw[56..].chunks_exact(meteora::BIN_SIZE)) {
            let id = start.checked_add(offset)?;
            let cached = meteora::u128_at(bin, 16);
            // Swaps move the active bin in the same direction as the fill.
            // MM and order fills share the stored price before swap and transfer fees.
            if cached > 0
                && (if zero_for_one {
                    id <= active
                } else {
                    id >= active
                })
            {
                best_price = Some(match best_price {
                    Some(price) if zero_for_one => price.max(cached),
                    Some(price) => price.min(cached),
                    None => cached,
                });
            }
        }
    }
    let price = BigUint::from(best_price?);
    let scale = BigUint::one() << 64usize;
    Some(if zero_for_one {
        (price, scale)
    } else {
        (scale, price)
    })
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{json, to_value};

    pub(crate) fn pool() -> Pool {
        serde_json::from_value(json!({
            "chain_key": "evm:31337",
            "pool_id": "pool",
            "protocol": v2_swap::PROFILE,
            "adapter_version": v2_swap::ADAPTER,
            "token0": "sell",
            "token1": "buy",
            "reserve0": "2000",
            "reserve1": "3000",
            "fee_numerator": 3,
            "fee_denominator": 1000,
            "token_behavior": "standard",
            "v2": {
                "factory": "factory",
                "code_sha256": v2_swap::PAIR_CODE_SHA256,
                "swap": {
                    "raw_balance0": "2000",
                    "raw_balance1": "3000",
                    "block_timestamp_last": 99,
                    "price0_cumulative_last": "0",
                    "price1_cumulative_last": "0",
                    "unlocked": true,
                    "factory_code_sha256": v2_swap::FACTORY_CODE_SHA256,
                    "bank_block_number": 1,
                    "bank_block_hash": format!("0x{:064x}", 1),
                    "bank_unix_timestamp": 100
                }
            }
        }))
        .unwrap()
    }

    pub(crate) fn edge(pool: &Pool, zero_for_one: bool) -> Edge {
        Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(),
            zero_for_one,
            to: if zero_for_one {
                &pool.token1
            } else {
                &pool.token0
            }
            .clone(),
        }
    }

    #[test]
    fn graph_bound_requires_complete_traversal_and_model_coverage() {
        use std::{sync::atomic::AtomicBool, time::Duration};

        let mut pools: Vec<Pool> = [
            ("ab", "a", "b"),
            ("ac", "a", "c"),
            ("bc", "b", "c"),
            ("bd", "b", "d"),
            ("cd", "c", "d"),
        ]
        .into_iter()
        .map(|(id, from, to)| {
            let mut pool = pool();
            pool.pool_id = id.into();
            pool.token0 = from.into();
            pool.token1 = to.into();
            pool.protocol = "uniswap-v2".into();
            pool.adapter_version = "uniswap-v2/1".into();
            pool.v2 = None;
            pool
        })
        .collect();
        let cancel = AtomicBool::new(false);
        let scan = |pools: &[Pool], hops, expansions, deadline| {
            PoolIndex::new(pools)
                .unwrap()
                .evaluate_graph(
                    &Graph::build(pools).unwrap(),
                    ("a", "d"),
                    Budget {
                        split_parts: 1,
                        max_hops: hops,
                        max_candidates: 1,
                        max_expansions: expansions,
                    },
                    SearchControl {
                        cancel: &cancel,
                        deadline,
                    },
                    Objective::ExactIn {
                        input: &"15".parse().unwrap(),
                        selected_output: &"15".parse().unwrap(),
                    },
                )
                .unwrap()
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        // At two hops, both paths reach the target through a separate middle token.
        let graph_bound = scan(&pools, 2, 8, deadline).unwrap();
        assert_eq!(graph_bound.bound.candidate_paths, 2);
        assert_eq!(graph_bound.scan.examined_edges, 4);
        assert_eq!(graph_bound.scan.max_examined_edges, 8);
        assert!(scan(&pools, 2, 4, deadline).is_some());
        assert!(scan(&pools, 2, 3, deadline).is_none());
        assert!(scan(&pools, 2, 8, Instant::now()).is_none());
        cancel.store(true, Ordering::Relaxed);
        assert!(scan(&pools, 2, 8, deadline).is_none());
        cancel.store(false, Ordering::Relaxed);

        // The third hop enables two paths that trade B/C in opposite directions.
        assert!(scan(&pools, 3, 128, deadline).is_none());
        pools[2].protocol = "fixture-cpmm".into();
        pools[2].adapter_version = "fixture-cpmm/1".into();
        assert!(scan(&pools, 2, 8, deadline).is_some());
        pools[1].protocol = "fixture-cpmm".into();
        pools[1].adapter_version = "fixture-cpmm/1".into();
        assert!(scan(&pools, 2, 8, deadline).is_none());
        pools[1].protocol = "uniswap-v2".into();
        pools[1].adapter_version = "uniswap-v2/1".into();
        let disconnected = pools[2].clone();
        for n in 0..130 {
            let mut pool = disconnected.clone();
            pool.pool_id = format!("disconnected-{n}");
            pool.token0 = "separate-0".into();
            pool.token1 = "separate-1".into();
            pools.push(pool);
        }
        assert_eq!(scan(&pools, 2, 8, deadline).unwrap().scan.examined_edges, 4);
        let template = pools[0].clone();
        for n in 0..130 {
            let mut pool = template.clone();
            pool.pool_id = format!("dead-end-{n}");
            pool.token0 = "a".into();
            pool.token1 = format!("dead-end-token-{n}");
            pools.push(pool);
            if n == 2 {
                let indexed = scan(&pools, 2, 5, deadline).unwrap();
                assert_eq!(indexed.bound.candidate_paths, 2);
                assert_eq!(indexed.scan.examined_edges, 4);
            }
        }
        let indexed = scan(&pools, 2, 4, deadline).unwrap();
        assert_eq!(indexed.bound.candidate_paths, 2);
        assert_eq!(indexed.scan.examined_edges, 4);
        assert!(scan(&pools, 2, 3, deadline).is_none());
        for n in 0..2 {
            let mut first = pools[0].clone();
            first.pool_id = format!("parallel-first-{n}");
            let mut last = pools[3].clone();
            last.pool_id = format!("parallel-last-{n}");
            pools.extend([first, last]);
        }
        let indexed = scan(&pools, 2, 10, deadline).unwrap();
        assert_eq!(indexed.bound.candidate_paths, 10);
        assert_eq!(indexed.scan.examined_edges, 8);
        assert!(scan(&pools, 2, 9, deadline).is_none());
    }

    #[test]
    fn bounds_round_outward_and_allow_same_direction_sharing() {
        let pools = [pool()];
        let forward = [edge(&pools[0], true)];
        let paths = [forward.as_slice(), forward.as_slice()];
        let quote_in = evaluate(
            &pools,
            paths,
            Objective::ExactIn {
                input: &"100".parse().unwrap(),
                selected_output: &"142".parse().unwrap(),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            to_value(quote_in).unwrap(),
            json!({
                "scope": "RETAINED_STANDARD_V2_PATHS_AT_SNAPSHOT",
                "objective": "GROSS_OUTPUT_UPPER_BOUND",
                "candidatePaths": 2,
                "limitAtoms": "145",
                "gapAtoms": "3",
            })
        );
        let quote_out = evaluate(
            &pools,
            paths,
            Objective::ExactOut {
                output: &"142".parse().unwrap(),
                selected_input: &"100".parse().unwrap(),
            },
        )
        .unwrap()
        .unwrap();
        assert_eq!(quote_out.limit_atoms, "98");
        assert_eq!(quote_out.gap_atoms, "2");
    }

    #[test]
    fn reverse_shared_directions_and_unreconciled_reserves_disable_the_bound() {
        let mut pools = [pool()];
        let forward = [edge(&pools[0], true)];
        let reverse = [edge(&pools[0], false)];
        assert!(max_path_rate(
            &PoolIndex::new(&pools).unwrap().by_id,
            [forward.as_slice(), reverse.as_slice()],
            || true,
        )
        .is_none());
        pools[0]
            .v2
            .as_mut()
            .unwrap()
            .swap
            .as_mut()
            .unwrap()
            .raw_balance0 = "2001".parse().unwrap();
        assert!(max_path_rate(
            &PoolIndex::new(&pools).unwrap().by_id,
            [forward.as_slice()],
            || true,
        )
        .is_none());
    }

    #[test]
    fn unequal_reserve_curves_close_both_integer_gaps_when_one_pool_wins() {
        let mut strong = pool();
        strong.protocol = "uniswap-v2".into();
        strong.adapter_version = "uniswap-v2/1".into();
        strong.v2 = None;
        strong.reserve0 = "1000".parse().unwrap();
        strong.reserve1 = "2000".parse().unwrap();
        let mut weak = strong.clone();
        weak.pool_id = format!("0x{:040x}", 100);
        weak.reserve1 = "1100".parse().unwrap();
        let pools = [strong, weak];
        let routes = [[edge(&pools[0], true)], [edge(&pools[1], true)]];
        let swap = |pool: &Pool, input: u128| {
            if input == 0 {
                return 0;
            }
            997 * input * pool.reserve1.0.to_string().parse::<u128>().unwrap()
                / (1000 * pool.reserve0.0.to_string().parse::<u128>().unwrap() + 997 * input)
        };
        let best_output = |input| {
            (0..=input)
                .map(|left| swap(&pools[0], left) + swap(&pools[1], input - left))
                .max()
                .unwrap()
        };
        let output = best_output(100);
        let input = (1..=100)
            .find(|&amount| best_output(amount) >= output)
            .unwrap();
        assert_eq!((input, output), (100, 181));
        for (objective, expected) in [
            (
                Objective::ExactIn {
                    input: &Amount(input.into()),
                    selected_output: &Amount(output.into()),
                },
                "181",
            ),
            (
                Objective::ExactOut {
                    output: &Amount(output.into()),
                    selected_input: &Amount(input.into()),
                },
                "100",
            ),
        ] {
            let bound = evaluate(&pools, routes.iter().map(|path| path.as_slice()), objective)
                .unwrap()
                .unwrap();
            assert_eq!(bound.limit_atoms, expected);
            assert_eq!(bound.gap_atoms, "0");
        }
    }

    #[test]
    fn reserve_v2_bound_covers_off_grid_allocations_and_repeated_shared_fills() {
        let reserves = [(31u128, 120u128), (53, 100), (89, 160)];
        let pools = reserves.map(|_| pool());
        let pools = pools
            .into_iter()
            .zip(reserves)
            .enumerate()
            .map(|(index, (mut pool, (a, b)))| {
                pool.pool_id = format!("0x{:040x}", index + 100);
                pool.token0 = format!("0x{:040x}", if index == 2 { 2 } else { 1 });
                pool.token1 = format!("0x{:040x}", if index == 2 { 3 } else { 2 });
                pool.protocol = if index == 1 {
                    "sushiswap-v2"
                } else {
                    "uniswap-v2"
                }
                .into();
                pool.adapter_version = xone_domain::protocols::protocol(&pool.protocol)
                    .unwrap()
                    .adapter
                    .into();
                pool.reserve0 = Amount(a.into());
                pool.reserve1 = Amount(b.into());
                let identity = pool.v2.as_mut().unwrap();
                identity.factory = format!("0x{:040x}", 9);
                identity.swap = None;
                pool
            })
            .collect::<Vec<_>>();
        for forward in [true, false] {
            let routes = if forward {
                [[0, 2], [1, 2]]
            } else {
                [[2, 0], [2, 1]]
            };
            let paths = routes.map(|route| route.map(|i| edge(&pools[i], forward)));
            let oriented = reserves.map(|(a, b)| if forward { (a, b) } else { (b, a) });
            let reference = |legs: [(usize, u128); 3], exact_out| {
                let mut state = oriented;
                let mut total = 0;
                for (route, amount) in legs.into_iter().filter(|(_, amount)| *amount > 0) {
                    let mut value = amount;
                    let [first, second] = routes[route];
                    let indices = if exact_out {
                        [second, first]
                    } else {
                        [first, second]
                    };
                    for index in indices {
                        let (reserve_in, reserve_out) = &mut state[index];
                        let (input, output) = if exact_out {
                            if value >= *reserve_out {
                                return None;
                            }
                            let input =
                                (*reserve_in * value * 1000).div_ceil((*reserve_out - value) * 997);
                            (input, value)
                        } else {
                            let output =
                                value * 997 * *reserve_out / (*reserve_in * 1000 + value * 997);
                            if output == 0 {
                                return None;
                            }
                            (value, output)
                        };
                        *reserve_in += input;
                        *reserve_out -= output;
                        value = if exact_out { input } else { output };
                    }
                    total += value;
                }
                Some(total)
            };

            let path_slices = paths.each_ref().map(|path| path.as_slice());
            let rates = max_path_rate(
                &PoolIndex::new(&pools).unwrap().by_id,
                path_slices,
                || true,
            )
            .unwrap();
            let mut tighter_in = false;
            let mut tighter_out = false;
            for amount in 1u128..=45 {
                let allocations = (0..=amount).flat_map(|first| {
                    (0..=amount - first).flat_map(move |second| {
                        let third = amount - first - second;
                        [
                            [(0, first), (1, second), (0, third)],
                            [(1, first), (0, second), (1, third)],
                        ]
                    })
                });
                if let Some(best) = allocations
                    .clone()
                    .filter_map(|legs| reference(legs, false))
                    .max()
                {
                    let bound = evaluate(
                        &pools,
                        path_slices,
                        Objective::ExactIn {
                            input: &Amount(amount.into()),
                            selected_output: &Amount(best.into()),
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let limit = bound.limit_atoms.parse::<BigUint>().unwrap();
                    let linear = BigUint::from(amount) * &rates.output / &rates.input;
                    assert!(BigUint::from(best) <= limit && limit <= linear);
                    tighter_in |= limit < linear;
                }
                if let Some(best) = allocations.filter_map(|legs| reference(legs, true)).min() {
                    let bound = evaluate(
                        &pools,
                        path_slices,
                        Objective::ExactOut {
                            output: &Amount(amount.into()),
                            selected_input: &Amount(best.into()),
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let limit = bound.limit_atoms.parse::<BigUint>().unwrap();
                    let linear = (BigUint::from(amount) * &rates.input + &rates.output - 1u8)
                        / &rates.output;
                    assert!(linear <= limit && limit <= BigUint::from(best));
                    tighter_out |= limit > linear;
                }
            }
            assert!(tighter_in && tighter_out);
        }
    }

    #[test]
    fn pancake_v2_bound_covers_every_integer_split_in_both_directions() {
        let pools = [(29, 100), (73, 31)].map(|(reserve0, reserve1)| {
            serde_json::from_value::<Pool>(json!({
                "chain_key": "evm:56",
                "pool_id": format!("0x{reserve0:040x}"),
                "protocol": "pancake-v2",
                "adapter_version": "pancake-v2/core-1",
                "token0": format!("0x{:040x}", 1),
                "token1": format!("0x{:040x}", 2),
                "reserve0": reserve0.to_string(),
                "reserve1": reserve1.to_string(),
                "fee_numerator": 25,
                "fee_denominator": 10000,
                "token_behavior": "standard",
                "v2": {"factory": format!("0x{:040x}", 3), "code_sha256": "ab".repeat(32)}
            }))
            .unwrap()
        });
        let quote = |pool: &Pool, amount, direction, exact_out| {
            if amount == 0 {
                return Some(BigUint::zero());
            }
            let amount = Amount(BigUint::from(amount));
            if exact_out {
                xone_protocol_math::exact_out::quote_exact_out(pool, &amount, direction)
                    .ok()
                    .map(|swap| swap.amount_in.0)
            } else {
                xone_protocol_math::quote_exact_in(pool, &amount, direction)
                    .ok()
                    .map(|swap| swap.amount_out.0)
            }
        };
        for direction in [true, false] {
            let edges = [[edge(&pools[0], direction)], [edge(&pools[1], direction)]];
            let paths = edges.each_ref().map(|path| path.as_slice());
            let (reserve_in, reserve_out) = if direction { (29u32, 100u32) } else { (31, 73) };
            for input in 1u32..=100 {
                if let Some(best) = (0..=input)
                    .filter_map(|left| {
                        Some(
                            quote(&pools[0], left, direction, false)?
                                + quote(&pools[1], input - left, direction, false)?,
                        )
                    })
                    .max()
                {
                    let bound = evaluate(
                        &pools,
                        paths,
                        Objective::ExactIn {
                            input: &Amount(input.into()),
                            selected_output: &Amount(best.clone()),
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let expected = BigUint::from(input * reserve_out * 9975 / (reserve_in * 10000));
                    let limit = bound.limit_atoms.parse::<BigUint>().unwrap();
                    assert!(best <= limit && limit <= expected);
                    assert_eq!(bound.gap_atoms, (&limit - best).to_string());
                    assert_eq!(bound.candidate_paths, 2);
                }
                if let Some(best) = (0..=input)
                    .filter_map(|left| {
                        Some(
                            quote(&pools[0], left, direction, true)?
                                + quote(&pools[1], input - left, direction, true)?,
                        )
                    })
                    .min()
                {
                    let bound = evaluate(
                        &pools,
                        paths,
                        Objective::ExactOut {
                            output: &Amount(input.into()),
                            selected_input: &Amount(best.clone()),
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let numerator = input * reserve_in * 10_000;
                    let denominator = reserve_out * 9_975;
                    let expected = BigUint::from(numerator.div_ceil(denominator));
                    let limit = bound.limit_atoms.parse::<BigUint>().unwrap();
                    assert!(expected <= limit && limit <= best);
                    assert_eq!(bound.gap_atoms, (best - limit).to_string());
                    assert_eq!(bound.candidate_paths, 2);
                }
            }
        }
    }

    fn volatile_pool(protocol: &str) -> Pool {
        serde_json::from_value(json!({
            "chain_key": "evm:31337",
            "pool_id": format!("0x{:040x}", 5),
            "protocol": protocol,
            "adapter_version": xone_domain::protocols::protocol(protocol).unwrap().adapter,
            "token0": format!("0x{:040x}", 1),
            "token1": format!("0x{:040x}", 2),
            "reserve0": "1000000",
            "reserve1": "2000000",
            "fee_numerator": 30,
            "fee_denominator": 10000,
            "token_behavior": "standard",
            "stable": {
                "factory": format!("0x{:040x}", 3),
                "factory_code_sha256": "12".repeat(32),
                "code_sha256": "ab".repeat(32),
                "rate0": "1000000000000000000",
                "rate1": "1000000",
                "amplification": "0",
                "admin_fee": 0,
                "max_iterations": 255
            }
        }))
        .unwrap()
    }

    #[test]
    fn volatile_bound_remains_conservative_when_fee_rounds_to_zero() {
        for protocol in ["aerodrome-v2-volatile", "velodrome-v2-volatile"] {
            let pools = [volatile_pool(protocol)];
            let graph = Graph::build(&pools).unwrap();
            let index = PoolIndex::new(&pools).unwrap();
            for direction in [true, false] {
                let edges = [edge(&pools[0], direction)];
                let input = Amount(200u32.into());
                let swap =
                    xone_protocol_math::quote_exact_in(&pools[0], &input, direction).unwrap();
                let expected_output = if direction { "399" } else { "99" };
                assert_eq!(swap.amount_out.to_string(), expected_output);
                let bound = evaluate(
                    &pools,
                    [edges.as_slice()],
                    Objective::ExactIn {
                        input: &input,
                        selected_output: &swap.amount_out,
                    },
                )
                .unwrap()
                .unwrap();
                assert_eq!(bound.limit_atoms, expected_output);
                assert_eq!(bound.gap_atoms, "0");
                assert_eq!(
                    bound.scope,
                    "RETAINED_SUPPORTED_CONSTANT_PRODUCT_PATHS_AT_SNAPSHOT"
                );
                let (sell, buy) = if direction {
                    (&pools[0].token0, &pools[0].token1)
                } else {
                    (&pools[0].token1, &pools[0].token0)
                };
                let graph_bound = index
                    .evaluate_graph(
                        &graph,
                        (sell, buy),
                        Budget {
                            max_hops: 1,
                            split_parts: 1,
                            max_candidates: 1,
                            max_expansions: 2
                        },
                        SearchControl {
                            cancel: &std::sync::atomic::AtomicBool::new(false),
                            deadline: Instant::now() + std::time::Duration::from_secs(1)
                        },
                        Objective::ExactIn {
                            input: &input,
                            selected_output: &swap.amount_out
                        },
                    )
                    .unwrap()
                    .unwrap();
                assert_eq!(graph_bound.bound.scope, "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_GRAPH");
                assert_eq!(graph_bound.bound.candidate_paths, 1);
                assert_eq!(graph_bound.bound.limit_atoms, bound.limit_atoms);
                assert_eq!(graph_bound.bound.gap_atoms, bound.gap_atoms);
                assert!(!graph_bound.bound.has_strict_delivery());
                let exact = xone_protocol_math::exact_out::quote_exact_out(
                    &pools[0],
                    &swap.amount_out,
                    direction,
                )
                .unwrap();
                let lower = evaluate(
                    &pools,
                    [edges.as_slice()],
                    Objective::ExactOut {
                        output: &swap.amount_out,
                        selected_input: &exact.amount_in,
                    },
                )
                .unwrap()
                .unwrap();
                assert_eq!(lower.limit_atoms, if direction { "200" } else { "199" });
                assert_eq!(lower.gap_atoms, "0");
                assert!(!lower.has_strict_delivery());
            }
        }
    }

    #[test]
    fn raydium_curve_requires_verified_ledgers_and_standard_transfers() {
        let pool: Pool =
            serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json"))
                .unwrap();
        let route = [edge(&pool, true)];
        let amount = Amount(1_000_000u32.into());
        let selected = Amount::zero();
        let bound = |p: &Pool| {
            evaluate(
                std::slice::from_ref(p),
                [route.as_slice()],
                Objective::ExactIn {
                    input: &amount,
                    selected_output: &selected,
                },
            )
            .unwrap()
        };
        assert!(!bound(&pool).unwrap().has_strict_delivery());
        let mut drift = pool.clone();
        drift.raydium_cpmm.as_mut().unwrap().protocol_fees0 += 1;
        assert!(bound(&drift).is_none());
        let mut taxed = pool.clone();
        taxed.token_behavior = "transfer-fee".into();
        assert!(bound(&taxed).is_none());
        let mut exhausted = pool;
        exhausted.raydium_cpmm.as_mut().unwrap().creator_fee_rate = 1_000_000;
        assert!(bound(&exhausted).is_none());
    }

    #[test]
    fn volatile_and_raydium_off_grid_splits_improve_both_objectives_after_integer_replay() {
        use crate::search::{off_grid_proposals, OptimizationLimits};
        let volatile = ["aerodrome-v2-volatile", "velodrome-v2-volatile"].map(|protocol| {
            let mut pools = [volatile_pool(protocol), volatile_pool(protocol)];
            pools[1].pool_id = format!("0x{:040x}", 6);
            pools[1].reserve0 = Amount(2_000_000u32.into());
            pools[1].reserve1 = Amount(4_000_000u32.into());
            for pool in &mut pools {
                let pool = &mut **pool;
                let state = pool.stable.as_mut().unwrap();
                state.raw_balance0 = Some(pool.reserve0.clone());
                state.raw_balance1 = Some(pool.reserve1.clone());
            }
            pools
        });
        let cpmm: Pool =
            serde_json::from_str(include_str!("../../../test/contracts/raydium-state.json"))
                .unwrap();
        let mut raydium = [cpmm.clone(), cpmm];
        raydium[1].pool_id = "9SNtBf6xU8NtKksWQcw4pHqhNguzuc5jvjg68gzTQmso".into();
        for (i, pool) in raydium.iter_mut().enumerate() {
            let state = pool.raydium_cpmm.as_mut().unwrap();
            if i == 1 {
                state.vault0 = "4pKpaEbYfLmCba11Zz9o1V2Ter2FR1mdoeaQ1abjqXxE".into();
                state.vault1 = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d".into();
            }
            state.creator_fee_on = 1;
            let (x, y) = state.net_reserves().unwrap();
            let size = (i as u64 + 1) * 1_000_000;
            state.raw_vault0 = state.raw_vault0 - x + size;
            state.raw_vault1 = state.raw_vault1 - y + 2 * size;
            pool.reserve0 = Amount(size.into());
            pool.reserve1 = Amount((2 * size).into());
        }
        for pools in volatile.into_iter().chain([raydium]) {
            for direction in [true, false] {
                let routes = pools.each_ref().map(|pool| [edge(pool, direction)]);
                let paths = routes.each_ref().map(|route| route.as_slice());
                let amount = Amount(100_000u32.into());
                for quantity in [Quantity::Input, Quantity::Output] {
                    let plans = off_grid_proposals(
                        &pools,
                        paths.into_iter().enumerate(),
                        &amount,
                        OptimizationLimits {
                            parts: 2,
                            max_splits: 2,
                            max_evaluations: 32,
                        },
                        quantity,
                        || true,
                    );
                    let quote = |index: usize, share: &Amount| match quantity {
                        Quantity::Input => {
                            xone_protocol_math::quote_exact_in(&pools[index], share, direction)
                                .unwrap()
                                .amount_out
                                .0
                        }
                        Quantity::Output => {
                            xone_protocol_math::exact_out::quote_exact_out(
                                &pools[index],
                                share,
                                direction,
                            )
                            .unwrap()
                            .amount_in
                            .0
                        }
                    };
                    let whole = quote(1, &amount);
                    assert!(plans.iter().any(|plan| {
                        assert_eq!(plan.iter().map(|(_, x)| x).sum::<BigUint>(), amount.0);
                        let total = plan
                            .iter()
                            .map(|(i, x)| quote(*i, &Amount(x.clone())))
                            .sum::<BigUint>();
                        let selected = Amount(total.clone());
                        let objective = match quantity {
                            Quantity::Input => Objective::ExactIn {
                                input: &amount,
                                selected_output: &selected,
                            },
                            Quantity::Output => Objective::ExactOut {
                                output: &amount,
                                selected_input: &selected,
                            },
                        };
                        let bound = evaluate(&pools, paths, objective).unwrap().unwrap();
                        let limit = bound.limit_atoms.parse::<BigUint>().unwrap();
                        let gap = bound.gap_atoms.parse::<BigUint>().unwrap();
                        match quantity {
                            Quantity::Input => total > whole && &total + gap == limit,
                            Quantity::Output => total < whole && limit + gap == total,
                        }
                    }));
                }
            }
        }
    }

    #[test]
    fn volatile_curve_rejects_balance_drift_and_stable_invariants() {
        for protocol in ["aerodrome-v2-volatile", "velodrome-v2-volatile"] {
            let mut pool = volatile_pool(protocol);
            for raw in [999_999u32, 1_000_001] {
                let data = &mut *pool;
                let state = data.stable.as_mut().unwrap();
                state.raw_balance0 = Some(Amount(raw.into()));
                state.raw_balance1 = Some(data.reserve1.clone());
                for direction in [true, false] {
                    assert!(step_rate(&pool, &edge(&pool, direction)).is_none());
                }
            }
            let stable = volatile_pool(&protocol.replace("volatile", "stable"));
            assert!(step_rate(&stable, &edge(&stable, true)).is_none());
        }
    }

    #[test]
    fn concentrated_bounds_hold_across_tick_crossings_in_both_directions() {
        let original: Pool =
            serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
        let sqrt_price = xone_domain::v3::sqrt_ratio_at_tick(60).unwrap();
        let price_squared = &sqrt_price * &sqrt_price;
        let scale = BigUint::one() << 192usize;
        for protocol in ["uniswap-v3", "pancake-v3", "aerodrome-slipstream"] {
            let mut v3_pool = original.clone();
            v3_pool.protocol = protocol.into();
            v3_pool.adapter_version = xone_domain::protocols::protocol(protocol)
                .unwrap()
                .adapter
                .into();
            let state = v3_pool.v3.as_mut().unwrap();
            if protocol == "aerodrome-slipstream" {
                state.factory_code_sha256 = "ab".repeat(32);
            }
            state.tick = 60;
            state.sqrt_price_x96 = Amount(sqrt_price.clone());
            let mut reserve_pool = pool();
            reserve_pool.pool_id = format!("0x{:040x}", 19);
            reserve_pool.token0 = v3_pool.token0.clone();
            reserve_pool.token1 = v3_pool.token1.clone();
            reserve_pool.protocol = "uniswap-v2".into();
            reserve_pool.adapter_version = "uniswap-v2/1".into();
            reserve_pool.v2 = None;
            reserve_pool.reserve0 = "2000000000".parse().unwrap();
            reserve_pool.reserve1 = reserve_pool.reserve0.clone();
            let pools = [v3_pool, reserve_pool];
            let graph = Graph::build(&pools).unwrap();
            let index = PoolIndex::new(&pools).unwrap();
            let cancelled = std::sync::atomic::AtomicBool::new(false);
            for direction in [true, false] {
                let edges = [edge(&pools[0], direction)];
                let (sell, buy) = if direction {
                    (&pools[0].token0, &pools[0].token1)
                } else {
                    (&pools[0].token1, &pools[0].token0)
                };
                let (numerator, denominator) = if direction {
                    (&price_squared, &scale)
                } else {
                    (&scale, &price_squared)
                };
                for amount in [1_000u32, 32_000_000] {
                    let amount = Amount(amount.into());
                    let (exact_in, steps_in) = xone_protocol_math::v3::quote_exact_in_with_trace(
                        &pools[0], &amount, direction,
                    )
                    .unwrap();
                    let (exact_out, steps_out) =
                        xone_protocol_math::v3::quote_exact_out_with_trace(
                            &pools[0], &amount, direction,
                        )
                        .unwrap();
                    if amount.0 == BigUint::from(32_000_000u32) {
                        assert!(steps_in.iter().any(|step| step.crossed_tick.is_some()));
                        assert!(steps_out.iter().any(|step| step.crossed_tick.is_some()));
                    }
                    let upper = evaluate(
                        &pools,
                        [edges.as_slice()],
                        Objective::ExactIn {
                            input: &amount,
                            selected_output: &exact_in.amount_out,
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let upper_limit = upper.limit_atoms.parse::<BigUint>().unwrap();
                    let linear_upper = &amount.0 * numerator * 997u16 / (denominator * 1000u16);
                    assert!(exact_in.amount_out.0 <= upper_limit && upper_limit <= linear_upper);
                    let lower = evaluate(
                        &pools,
                        [edges.as_slice()],
                        Objective::ExactOut {
                            output: &amount,
                            selected_input: &exact_out.consumed_in,
                        },
                    )
                    .unwrap()
                    .unwrap();
                    let rate_numerator = numerator * 997u16;
                    let input_for_output = &amount.0 * denominator * 1000u16;
                    let lower_limit = lower.limit_atoms.parse::<BigUint>().unwrap();
                    let linear_lower =
                        (input_for_output + &rate_numerator - BigUint::one()) / rate_numerator;
                    assert!(linear_lower <= lower_limit && lower_limit <= exact_out.consumed_in.0);
                    if protocol == "aerodrome-slipstream" {
                        assert_eq!(upper_limit, linear_upper);
                        assert_eq!(lower_limit, linear_lower);
                    } else if amount.0 == BigUint::from(32_000_000u32) {
                        assert!(upper_limit < linear_upper && linear_lower < lower_limit);
                    }

                    for exact_out in [false, true] {
                        let half = Amount(&amount.0 / 2u8);
                        let remainder = Amount(&amount.0 - &half.0);
                        let (selected, expected) = if exact_out {
                            let costs = xone_protocol_math::exact_out::quote_exact_out(
                                &pools[0], &half, direction,
                            )
                            .unwrap()
                            .amount_in
                            .0 + xone_protocol_math::exact_out::quote_exact_out(
                                &pools[1], &remainder, direction,
                            )
                            .unwrap()
                            .amount_in
                            .0;
                            let trade = Amount(costs);
                            let rate = numerator.max(denominator);
                            let baseline = &amount.0 * denominator * 1000u16;
                            let divisor = rate * 997u16;
                            let expected = (baseline + &divisor - BigUint::one()) / divisor;
                            (trade, expected)
                        } else {
                            let proceeds =
                                xone_protocol_math::quote_exact_in(&pools[0], &half, direction)
                                    .unwrap()
                                    .amount_out
                                    .0
                                    + xone_protocol_math::quote_exact_in(
                                        &pools[1], &remainder, direction,
                                    )
                                    .unwrap()
                                    .amount_out
                                    .0;
                            let rate = numerator.max(denominator);
                            let expected = &amount.0 * rate * 997u16 / (denominator * 1000u16);
                            (Amount(proceeds), expected)
                        };
                        let objective = if exact_out {
                            Objective::ExactOut {
                                output: &amount,
                                selected_input: &selected,
                            }
                        } else {
                            Objective::ExactIn {
                                input: &amount,
                                selected_output: &selected,
                            }
                        };
                        let graph_bound = index
                            .evaluate_graph(
                                &graph,
                                (sell, buy),
                                Budget {
                                    max_hops: 1,
                                    split_parts: 2,
                                    max_candidates: 1,
                                    max_expansions: 2,
                                },
                                SearchControl {
                                    cancel: &cancelled,
                                    deadline: Instant::now() + std::time::Duration::from_secs(1),
                                },
                                objective,
                            )
                            .unwrap()
                            .unwrap();
                        assert_eq!(
                            graph_bound.bound.scope,
                            "ALL_SIMPLE_PATHS_WITHIN_HOP_LIMIT_ON_SUPPORTED_V2_V3_GRAPH"
                        );
                        assert_eq!(graph_bound.bound.candidate_paths, 2);
                        let limit = graph_bound.bound.limit_atoms.parse::<BigUint>().unwrap();
                        if exact_out {
                            assert!(expected <= limit && limit <= selected.0);
                        } else {
                            assert!(selected.0 <= limit && limit <= expected);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn v3_curve_uses_the_reachable_liquidity_and_proposes_off_grid_splits() {
        let mut thin: Pool =
            serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
        let state = thin.v3.as_mut().unwrap();
        state.tick = 180;
        state.sqrt_price_x96 = Amount(xone_domain::v3::sqrt_ratio_at_tick(state.tick).unwrap());
        state.liquidity = "1000000000".parse().unwrap();
        assert_eq!(
            v3_liquidity_ceiling(&thin, true, || true).unwrap().1,
            3_000_000_000
        );
        assert_eq!(
            v3_liquidity_ceiling(&thin, false, || true).unwrap().1,
            1_000_000_000
        );

        let mut deep = thin.clone();
        deep.pool_id = format!("0x{:040x}", 19);
        deep.v3.as_mut().unwrap().liquidity = "2000000000".parse().unwrap();
        let pools = [thin, deep];
        let edges = pools.each_ref().map(|pool| [edge(pool, false)]);
        let total: Amount = "6000000".parse().unwrap();
        for quantity in [Quantity::Input, Quantity::Output] {
            let proposals = crate::search::off_grid_proposals(
                &pools,
                edges.iter().map(|path| path.as_slice()).enumerate(),
                &total,
                crate::search::OptimizationLimits {
                    parts: 4,
                    max_splits: 2,
                    max_evaluations: 64,
                },
                quantity,
                || true,
            );
            let proposal = proposals.first().expect("distinct V3 liquidity curves");
            assert_eq!(
                proposal.iter().map(|(_, amount)| amount).sum::<BigUint>(),
                total.0
            );
            let (_, thin_share) = proposal.iter().find(|(index, _)| *index == 0).unwrap();
            assert!(thin_share * 4u8 > total.0 && thin_share * 2u8 < total.0);
            for (index, quantity_atoms) in proposal {
                let amount = Amount(quantity_atoms.clone());
                match quantity {
                    Quantity::Input => {
                        let swap = xone_protocol_math::v3::quote_exact_in(&pools[*index], &amount, false).unwrap();
                        assert_eq!(swap.consumed_in, amount);
                    }
                    Quantity::Output => {
                        let swap = xone_protocol_math::v3::quote_exact_out(&pools[*index], &amount, false).unwrap();
                        assert_eq!(swap.amount_out, amount);
                    }
                }
            }
        }
    }
}
