use crate::{exact_out::ExactOutAllocation, Allocation};
use num_bigint::BigUint;
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use xone_domain::{v2_swap, Amount, Pool};
use xone_routing::{evaluate_path, exact_out, Edge, Funds};

pub mod dag;
mod split;
pub use split::{
    BRANCH_EVALUATIONS, LARGE_BRANCH_PARTS, MAX_BRANCH_TRIPLE_ATOMS, MAX_BRANCH_TRIPLE_ESTIMATES,
    MAX_BRANCH_TRIPLE_HOPS, MAX_BRANCH_TRIPLE_OUTPUT_ATOMS, MAX_BRANCH_TRIPLE_OUTPUT_ESTIMATES,
    MAX_BRANCH_TRIPLE_PROPOSALS,
};

/// Per-basis, per-template work. Counters include failed attempts and
/// partial integer decision prefixes. A limit flag indicates skipped work,
/// independent of cancellation by the caller's clock.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchStats {
    pub integer_replays: usize,
    pub integer_truncated: bool,
    pub refinement_replays: usize,
    pub refinement_truncated: bool,
    /// Charged branch slots, including the merged segment for ordered grids.
    pub branch_evaluations: usize,
    pub branch_truncated: bool,
}

pub const CANDIDATE_VERSION: &str = "xone-shared-v2-suffix/3";
pub const PREFIX_CANDIDATE_VERSION: &str = "xone-shared-v2-prefix/3";

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct FlowStep {
    pub edges: Vec<Edge>,
    pub amount_in: Amount,
    pub amount_out: Amount,
    input_from_steps: Vec<usize>,
    pool_state_from_steps: Vec<usize>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct SharedFlowQuote {
    pub sell_amount: Amount,
    pub buy_amount: Amount,
    pub steps: Vec<FlowStep>,
}

impl SharedFlowQuote {
    fn improves_on(&self, other: &Self, exact_out: bool) -> bool {
        if exact_out {
            self.sell_amount < other.sell_amount
        } else {
            self.buy_amount > other.buy_amount
        }
    }
}

pub type SharedSuffixQuote = SharedFlowQuote;

enum BranchWork<'a> {
    Search(&'a dyn Fn() -> bool, &'a mut SearchStats),
    Replay(&'a [BigUint]),
}

impl BranchWork<'_> {
    fn can_continue(&self) -> bool {
        match self {
            Self::Search(check, _) => check(),
            Self::Replay(_) => true,
        }
    }
}

fn branch_amounts(steps: &[FlowStep], exact_out: bool) -> Vec<BigUint> {
    steps.iter().map(|step| {
        if exact_out { step.amount_out.0.clone() } else { step.amount_in.0.clone() }
    }).collect()
}

pub(crate) fn shares_pool<'a>(paths: impl IntoIterator<Item = &'a [Edge]>) -> bool {
    let mut seen = BTreeSet::new();
    let mut shared = false;
    for edge in paths.into_iter().flatten() {
        if edge.protocol != v2_swap::PROFILE {
            return false;
        }
        shared |= !seen.insert((&edge.pool_id, edge.zero_for_one));
    }
    shared
}

/// Replay fan-in through a shared physical suffix on a private snapshot.
/// Caller funds are partitioned among the prefixes, their outputs are spent
/// once by the suffix, and any prefix pools used more than once advance in
/// route order. The suffix only moves across operations on different pools.
pub fn quote_suffix(pools: &[Pool], allocation: &Allocation) -> Option<SharedSuffixQuote> {
    quote_suffix_with_budget(pools, allocation, &|| true)
}

pub fn quote_suffix_with_budget(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedSuffixQuote> {
    quote_suffix_with_stats(pools, allocation, can_continue).0
}

pub fn quote_suffix_with_stats(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedSuffixQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = suffix(pools, allocation, BranchWork::Search(can_continue, &mut stats));
    (quote, stats)
}

pub fn replay_suffix(pools: &[Pool], allocation: &Allocation, candidate: &SharedFlowQuote)
    -> Option<SharedFlowQuote>
{
    let (_, branches) = candidate.steps.split_last()?;
    suffix(pools, allocation, BranchWork::Replay(&branch_amounts(branches, false)))
        .filter(|replay| replay == candidate)
}

fn suffix(pools: &[Pool], allocation: &Allocation, work: BranchWork<'_>) -> Option<SharedSuffixQuote> {
    if !work.can_continue() {
        return None;
    }
    let routes = &allocation.routes;
    if routes.len() < 2 || !allocation.refund.0.is_zero() {
        return None;
    }
    let paths = routes
        .iter()
        .map(|r| (r.path.edges.as_slice(), r.path.tokens.as_slice()))
        .collect::<Vec<_>>();
    let (suffix, state) = shared_state(pools, &paths)?;
    let branches = paths
        .iter()
        .map(|(edges, _)| &edges[..edges.len() - suffix.len()])
        .collect::<Vec<_>>();
    let original = routes
        .iter()
        .map(|route| route.amount_in.0.clone())
        .collect::<Vec<_>>();
    select_split(
        state,
        &branches,
        &allocation.sell_amount,
        &original,
        None,
        work,
        |mut state, shares| {
            let mut merged_input = BigUint::zero();
            let mut steps = Vec::with_capacity(branches.len() + 1);
            for (branch, units) in branches.iter().zip(shares) {
                let amount_in = Amount::checked(units.clone()).ok()?;
                let amount_out = evaluate_path(&mut state, branch, &amount_in).ok()?;
                merged_input += &amount_out.0;
                steps.push(prefix_step(branch, amount_in, amount_out));
            }
            let merged_input = Amount::checked(merged_input).ok()?;
            let buy_amount = evaluate_path(&mut state, suffix, &merged_input).ok()?;
            Some(join_steps(
                steps,
                suffix,
                merged_input,
                allocation.sell_amount.clone(),
                buy_amount,
            ))
        },
    )
}

/// Price the suffix once, then source its full required input from the branches.
pub fn quote_suffix_exact_out(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
) -> Option<SharedSuffixQuote> {
    quote_suffix_exact_out_with_budget(pools, allocation, funds, &|| true)
}

pub fn quote_suffix_exact_out_with_budget(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedSuffixQuote> {
    quote_suffix_exact_out_with_stats(pools, allocation, funds, can_continue).0
}

pub fn quote_suffix_exact_out_with_stats(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedSuffixQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = suffix_exact_out(pools, allocation, funds, BranchWork::Search(can_continue, &mut stats));
    (quote, stats)
}

pub fn replay_suffix_exact_out(
    pools: &[Pool], allocation: &ExactOutAllocation, funds: Funds<'_>, candidate: &SharedFlowQuote,
) -> Option<SharedSuffixQuote> {
    let (_, branches) = candidate.steps.split_last()?;
    suffix_exact_out(pools, allocation, funds, BranchWork::Replay(&branch_amounts(branches, true)))
        .filter(|replay| replay == candidate)
}

fn suffix_exact_out(
    pools: &[Pool], allocation: &ExactOutAllocation, funds: Funds<'_>, work: BranchWork<'_>,
) -> Option<SharedSuffixQuote> {
    if !work.can_continue() {
        return None;
    }
    if allocation.routes.len() < 2
        || allocation.target_output.0.is_zero()
        || allocation.gross_buy_amount.is_some()
        || allocation
            .routes
            .iter()
            .any(|route| route.target_output.is_some())
    {
        return None;
    }
    let paths = allocation
        .routes
        .iter()
        .map(|r| (r.edges.as_slice(), r.tokens.as_slice()))
        .collect::<Vec<_>>();
    let (suffix, mut state) = shared_state(pools, &paths)?;
    let tail =
        exact_out::evaluate_path(&mut state, suffix, &allocation.target_output, funds).ok()?;
    if tail.amount_out != allocation.target_output || tail.target_output.is_some() {
        return None;
    }
    let branches = paths
        .iter()
        .map(|(edges, _)| &edges[..edges.len() - suffix.len()])
        .collect::<Vec<_>>();
    let original = partition(
        &tail.amount_in,
        &allocation.target_output,
        allocation.routes.iter().map(|r| &r.amount_out),
    )?;
    select_split(
        state,
        &branches,
        &tail.amount_in,
        &original,
        Some(funds),
        work,
        |mut state, shares| {
            let mut used = BigUint::zero();
            let mut steps = Vec::with_capacity(branches.len() + 1);
            for (branch, units) in branches.iter().zip(shares) {
                let target = Amount::checked(units.clone()).ok()?;
                let leg = exact_out::evaluate_path(&mut state, branch, &target, funds).ok()?;
                if leg.amount_out != target
                    || leg.target_output.is_some()
                    || leg.factory != tail.factory
                {
                    return None;
                }
                used += &leg.amount_in.0;
                if used > allocation.input_budget.0 {
                    return None;
                }
                steps.push(prefix_step(branch, leg.amount_in, target));
            }
            Some(join_steps(
                steps,
                suffix,
                tail.amount_in.clone(),
                Amount::checked(used).ok()?,
                tail.amount_out.clone(),
            ))
        },
    )
}

/// Spend the total input on the common prefix once, then split its output.
pub fn quote_prefix(pools: &[Pool], allocation: &Allocation) -> Option<SharedFlowQuote> {
    quote_prefix_with_budget(pools, allocation, &|| true)
}

pub fn quote_prefix_with_budget(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    quote_prefix_with_stats(pools, allocation, can_continue).0
}

pub fn quote_prefix_with_stats(
    pools: &[Pool],
    allocation: &Allocation,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedFlowQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = prefix(pools, allocation, BranchWork::Search(can_continue, &mut stats));
    (quote, stats)
}

pub fn replay_prefix(pools: &[Pool], allocation: &Allocation, candidate: &SharedFlowQuote)
    -> Option<SharedFlowQuote>
{
    let (_, branches) = candidate.steps.split_first()?;
    prefix(pools, allocation, BranchWork::Replay(&branch_amounts(branches, false)))
        .filter(|replay| replay == candidate)
}

fn prefix(pools: &[Pool], allocation: &Allocation, work: BranchWork<'_>) -> Option<SharedFlowQuote> {
    if !work.can_continue() {
        return None;
    }
    let routes = &allocation.routes;
    if routes.len() < 2 || !allocation.refund.0.is_zero() || allocation.sell_amount.0.is_zero() {
        return None;
    }
    let paths = routes
        .iter()
        .map(|r| (r.path.edges.as_slice(), r.path.tokens.as_slice()))
        .collect::<Vec<_>>();
    let (prefix, mut state) = prefix_state(pools, &paths)?;
    let prefix_output = evaluate_path(&mut state, prefix, &allocation.sell_amount).ok()?;
    let branches = paths
        .iter()
        .map(|(edges, _)| &edges[prefix.len()..])
        .collect::<Vec<_>>();
    let original = partition(
        &prefix_output,
        &allocation.sell_amount,
        routes.iter().map(|r| &r.amount_in),
    )?;
    select_split(
        state,
        &branches,
        &prefix_output,
        &original,
        None,
        work,
        |mut state, shares| {
            let mut steps = vec![prefix_step(
                prefix,
                allocation.sell_amount.clone(),
                prefix_output.clone(),
            )];
            let mut bought = BigUint::zero();
            for (branch, units) in branches.iter().zip(shares) {
                let input = Amount::checked(units.clone()).ok()?;
                let output = evaluate_path(&mut state, branch, &input).ok()?;
                bought += &output.0;
                steps.push(branch_step(branch, input, output));
            }
            link_pool_steps(&mut steps);
            Some(SharedFlowQuote {
                sell_amount: allocation.sell_amount.clone(),
                buy_amount: Amount::checked(bought).ok()?,
                steps,
            })
        },
    )
}

/// Price branch targets in execution order and acquire their exact combined
/// input once. Every prefix pool is disjoint from every branch.
pub fn quote_prefix_exact_out(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
) -> Option<SharedFlowQuote> {
    quote_prefix_exact_out_with_budget(pools, allocation, funds, &|| true)
}

pub fn quote_prefix_exact_out_with_budget(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> Option<SharedFlowQuote> {
    quote_prefix_exact_out_with_stats(pools, allocation, funds, can_continue).0
}

pub fn quote_prefix_exact_out_with_stats(
    pools: &[Pool],
    allocation: &ExactOutAllocation,
    funds: Funds<'_>,
    can_continue: &impl Fn() -> bool,
) -> (Option<SharedFlowQuote>, SearchStats) {
    let mut stats = SearchStats::default();
    let quote = prefix_exact_out(pools, allocation, funds, BranchWork::Search(can_continue, &mut stats));
    (quote, stats)
}

pub fn replay_prefix_exact_out(
    pools: &[Pool], allocation: &ExactOutAllocation, funds: Funds<'_>, candidate: &SharedFlowQuote,
) -> Option<SharedFlowQuote> {
    let (_, branches) = candidate.steps.split_first()?;
    prefix_exact_out(pools, allocation, funds, BranchWork::Replay(&branch_amounts(branches, true)))
        .filter(|replay| replay == candidate)
}

fn prefix_exact_out(
    pools: &[Pool], allocation: &ExactOutAllocation, funds: Funds<'_>, work: BranchWork<'_>,
) -> Option<SharedFlowQuote> {
    if !work.can_continue() {
        return None;
    }
    if allocation.routes.len() < 2
        || allocation.target_output.0.is_zero()
        || allocation.gross_buy_amount.is_some()
        || allocation
            .routes
            .iter()
            .any(|route| route.target_output.is_some())
    {
        return None;
    }
    let paths = allocation
        .routes
        .iter()
        .map(|r| (r.edges.as_slice(), r.tokens.as_slice()))
        .collect::<Vec<_>>();
    let (prefix, state) = prefix_state(pools, &paths)?;
    let branches = paths
        .iter()
        .map(|(edges, _)| &edges[prefix.len()..])
        .collect::<Vec<_>>();
    let original = allocation
        .routes
        .iter()
        .map(|route| route.amount_out.0.clone())
        .collect::<Vec<_>>();
    select_split(
        state,
        &branches,
        &allocation.target_output,
        &original,
        Some(funds),
        work,
        |mut state, shares| {
            let mut branch_input = BigUint::zero();
            let mut steps = Vec::with_capacity(branches.len() + 1);
            for (branch, units) in branches.iter().zip(shares) {
                let target = Amount::checked(units.clone()).ok()?;
                let quote = exact_out::evaluate_path(&mut state, branch, &target, funds).ok()?;
                if quote.amount_out != target || quote.target_output.is_some() {
                    return None;
                }
                branch_input += &quote.amount_in.0;
                steps.push(branch_step(branch, quote.amount_in, quote.amount_out));
            }
            let required = Amount::checked(branch_input).ok()?;
            let quote = exact_out::evaluate_path(&mut state, prefix, &required, funds).ok()?;
            if quote.amount_in.0 > allocation.input_budget.0
                || quote.amount_out != required
                || quote.target_output.is_some()
            {
                return None;
            }
            steps.insert(0, prefix_step(prefix, quote.amount_in.clone(), required));
            link_pool_steps(&mut steps);
            Some(SharedFlowQuote {
                sell_amount: quote.amount_in,
                buy_amount: allocation.target_output.clone(),
                steps,
            })
        },
    )
}

fn partition<'a>(
    amount: &Amount,
    basis_total: &Amount,
    weights: impl Iterator<Item = &'a Amount>,
) -> Option<Vec<BigUint>> {
    let mut cumulative = BigUint::zero();
    let mut distributed = BigUint::zero();
    let mut shares = Vec::new();
    for weight in weights {
        cumulative += &weight.0;
        if cumulative > basis_total.0 {
            return None;
        }
        let next = &amount.0 * &cumulative / &basis_total.0;
        shares.push(&next - &distributed);
        distributed = next;
    }
    (cumulative == basis_total.0).then_some(shares)
}

fn select_split(
    state: BTreeMap<String, Pool>,
    branches: &[&[Edge]],
    amount: &Amount,
    original: &[BigUint],
    funds: Option<Funds<'_>>,
    work: BranchWork<'_>,
    replay: impl Fn(BTreeMap<String, Pool>, &[BigUint]) -> Option<SharedFlowQuote>,
) -> Option<SharedFlowQuote> {
    if original.iter().sum::<BigUint>() != amount.0 {
        return None;
    }
    let (can_continue, stats) = match work {
        BranchWork::Search(check, stats) => (check, stats),
        BranchWork::Replay(shares) => {
            if shares.len() != branches.len() || shares.iter().any(BigUint::is_zero)
                || shares.iter().sum::<BigUint>() != amount.0
            {
                return None;
            }
            return replay(state, shares);
        }
    };
    if split::branches_share_pool(branches) {
        if !can_continue() {
            return None;
        }
        let slots = branches.len() + 1;
        stats.branch_evaluations += slots;
        let mut best = replay(state.clone(), original);
        for shares in split::ordered_grid(&amount.0, branches.len(), stats) {
            if !can_continue() {
                return best;
            }
            if shares != original {
                stats.branch_evaluations += slots;
                let adjusted = replay(state.clone(), &shares);
                best = preferred_flow(best, adjusted, funds.is_some());
            }
        }
        return best;
    }
    if !can_continue() {
        return None;
    }
    let basis = replay(state.clone(), original);
    let refined = split::refine(
        &amount.0,
        original,
        branches,
        &state,
        funds,
        stats,
        &can_continue,
    );
    let exact_out = funds.is_some();
    let total = split::triple_total(&amount.0, branches, exact_out);
    let mut best = basis;
    if let Some(shares) = &refined {
        if !can_continue() {
            return best;
        }
        if total.is_none() {
            return preferred_flow(best, replay(state, shares), exact_out);
        }
        best = preferred_flow(best, replay(state.clone(), shares), exact_out);
    }
    let Some(total) = total else { return best };
    if BRANCH_EVALUATIONS - stats.branch_evaluations < branches.len() {
        stats.branch_truncated = true;
        return best;
    }
    let Some(seed) = split::triple_seed(total, branches, &state, exact_out, can_continue) else {
        return best;
    };
    if seed == original || refined.as_ref() == Some(&seed) || !can_continue() {
        return best;
    }
    // The reserve estimate can only nominate a candidate. Charge all three
    // branches and compare the complete replay, including the common leg.
    stats.branch_evaluations += branches.len();
    preferred_flow(best, replay(state, &seed), exact_out)
}

fn preferred_flow(
    basis: Option<SharedFlowQuote>,
    adjusted: Option<SharedFlowQuote>,
    exact_out: bool,
) -> Option<SharedFlowQuote> {
    match (basis, adjusted) {
        (Some(basis), Some(adjusted)) => Some(if adjusted.improves_on(&basis, exact_out) {
            adjusted
        } else {
            basis
        }),
        (basis, adjusted) => basis.or(adjusted),
    }
}

fn shared_state<'a>(
    pools: &[Pool],
    paths: &[(&'a [Edge], &[String])],
) -> Option<(&'a [Edge], BTreeMap<String, Pool>)> {
    let (reference, _) = *paths.first()?;
    let suffix_len = (1..reference.len())
        .take_while(|&len| {
            paths.iter().all(|(edges, _)| {
                edges.len() > len && edges.ends_with(&reference[reference.len() - len..])
            })
        })
        .last()?;
    let suffix = &reference[reference.len() - suffix_len..];
    Some((suffix, validated_state(pools, paths)?))
}

fn prefix_state<'a>(
    pools: &[Pool],
    paths: &[(&'a [Edge], &[String])],
) -> Option<(&'a [Edge], BTreeMap<String, Pool>)> {
    let (reference, _) = *paths.first()?;
    let prefix_len = (1..reference.len())
        .take_while(|&len| {
            paths
                .iter()
                .all(|(edges, _)| edges.len() > len && edges.starts_with(&reference[..len]))
        })
        .last()?;
    let prefix = &reference[..prefix_len];
    Some((prefix, validated_state(pools, paths)?))
}

fn validated_state(
    pools: &[Pool],
    paths: &[(&[Edge], &[String])],
) -> Option<BTreeMap<String, Pool>> {
    let (_, tokens) = *paths.first()?;
    let by_id: BTreeMap<_, _> = pools.iter().map(|p| (p.pool_id.as_str(), p)).collect();
    if by_id.len() != pools.len() {
        return None;
    }
    let mut state = BTreeMap::new();
    for (edges, path_tokens) in paths {
        if path_tokens.len() != edges.len() + 1
            || path_tokens.first() != tokens.first()
            || path_tokens.last() != tokens.last()
            || path_tokens.iter().collect::<BTreeSet<_>>().len() != path_tokens.len()
            || edges
                .iter()
                .map(|e| &e.pool_id)
                .collect::<BTreeSet<_>>()
                .len()
                != edges.len()
        {
            return None;
        }
        for (edge, pair) in edges.iter().zip(path_tokens.windows(2)) {
            let &pool = by_id.get(edge.pool_id.as_str())?;
            let (from, to) = if edge.zero_for_one {
                (&pool.token0, &pool.token1)
            } else {
                (&pool.token1, &pool.token0)
            };
            if pool.protocol != v2_swap::PROFILE
                || edge.protocol != pool.protocol
                || pool.token_behavior != "standard"
                || edge.from_token.is_some()
                || from != &pair[0]
                || to != &pair[1]
                || to != &edge.to
            {
                return None;
            }
            state
                .entry(edge.pool_id.clone())
                .or_insert_with(|| pool.clone());
        }
    }
    Some(state)
}

fn prefix_step(edges: &[Edge], amount_in: Amount, amount_out: Amount) -> FlowStep {
    FlowStep {
        edges: edges.to_vec(),
        amount_in,
        amount_out,
        input_from_steps: Vec::new(),
        pool_state_from_steps: Vec::new(),
    }
}

fn branch_step(edges: &[Edge], amount_in: Amount, amount_out: Amount) -> FlowStep {
    let mut step = prefix_step(edges, amount_in, amount_out);
    step.input_from_steps.push(0);
    step
}

fn link_pool_steps(steps: &mut [FlowStep]) {
    let mut last_pool_step = BTreeMap::new();
    for (index, step) in steps.iter_mut().enumerate() {
        step.pool_state_from_steps = step
            .edges
            .iter()
            .filter_map(|e| last_pool_step.insert(e.pool_id.as_str(), index))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
    }
}

fn join_steps(
    mut steps: Vec<FlowStep>,
    suffix: &[Edge],
    merged_input: Amount,
    sell_amount: Amount,
    buy_amount: Amount,
) -> SharedSuffixQuote {
    link_pool_steps(&mut steps);
    steps.push(FlowStep {
        edges: suffix.to_vec(),
        amount_in: merged_input,
        amount_out: buy_amount.clone(),
        input_from_steps: (0..steps.len()).collect(),
        pool_state_from_steps: Vec::new(),
    });
    SharedSuffixQuote {
        sell_amount,
        buy_amount,
        steps,
    }
}
