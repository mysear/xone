//! Ordered output-target allocation with exact integer conservation.
use crate::{
    constant_product_bound::{Bound, Objective},
    cost_scoring::{
        Admission, AdmissionEvaluator, Candidate, CandidateChecks, CandidateCost, CostEvaluator, CostOptimization,
        Scorer, SplitLeaders, MAX_SPLIT_REFINEMENT_STARTS,
    },
    reserve_curve_bound::Quantity,
    search::{
        balanced_fee_plans, balanced_shared_pair_plans, capacity_grid_plan, capacity_seed_results, CapacitySeed,
        early_split_neighbors, expand_split_route_neighbors, fee_probe_deadline,
        independent_grid_evaluation_end, independent_grid_replay_limit, independent_grid_scope, integer_split_neighbors,
        merge_split_route_neighbors, off_grid_proposals, on_grid, proposal_count,
        retain_grid_completion, select_fee_topologies, shared_pool_pairs, shared_split_order_neighbors,
        split_refinement_evaluation_end, split_route_replacements, split_topology, GridReplays,
        SplitGrid,
        EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR, GRID_ADMISSION_EVALUATION_DIVISOR,
        MAX_INDEPENDENT_GRID_PARTS, MIN_INDEPENDENT_GRID_EVALUATIONS,
    },
    AllocationExecution, OptimizationExecution, OptimizationLimits, RefinementExecution,
    MAX_SPLITS, REFINEMENT_CUTOFF,
};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde::{Deserialize, Serialize};
use std::{
    cmp::Ordering,
    collections::{btree_map::Entry, BTreeMap, BTreeSet},
    sync::atomic::AtomicBool,
    time::Instant,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_routing::{
    exact_out::{
        compare_input_rates, curve_ng_uses_external_state, evaluate_path_owned, split_family, ExactOutPathQuote,
        PreparedExactOutSnapshot, SHARED_CURVE_REPRICING_LIMIT,
    },
    Edge, Funds, SplitFamily,
};

pub const EXACT_OUT_GRID_PREFIXES_PER_CELL: usize = 4;

#[derive(Clone)]
struct GridPrefix {
    input: BigUint,
    gross: BigUint,
    surplus: BTreeMap<String, Amount>,
    key: u128,
    previous: Option<(usize, usize, usize, usize)>,
}

impl GridPrefix {
    fn quality(&self, other: &Self) -> Ordering {
        self.input
            .cmp(&other.input)
            .then_with(|| other.gross.cmp(&self.gross))
    }

    // Lower gross delivery can leave room for further surplus at the final
    // token. At equal input, both prefixes must deliver the same gross amount
    // before aggregate intermediate surplus alone can decide dominance.
    fn dominates(&self, other: &Self) -> bool {
        (self.input < other.input && self.gross <= other.gross
            || self.input == other.input && self.gross == other.gross)
            && self.surplus.iter().all(|(token, amount)| {
                other.surplus.get(token).is_some_and(|other| amount <= other)
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactOutProposal {
    pub edges: Vec<Edge>,
    pub amount_out: Amount,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExactOutAllocation {
    pub required_input: Amount,
    pub target_output: Amount,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gross_buy_amount: Option<Amount>,
    pub input_budget: Amount,
    pub unused_input_budget: Amount,
    pub routes: Vec<ExactOutPathQuote>,
}
impl ExactOutAllocation {
    pub fn gross_output(&self) -> &Amount {
        self.gross_buy_amount
            .as_ref()
            .unwrap_or(&self.target_output)
    }

    pub fn intermediate_surplus(&self) -> Result<BTreeMap<&str, Amount>> {
        let mut total = BTreeMap::new();
        for route in &self.routes {
            for (token, amount) in &route.intermediate_surplus {
                let entry = total.entry(token.as_str()).or_insert_with(Amount::zero);
                *entry = Amount::checked(&entry.0 + &amount.0)?;
            }
        }
        Ok(total)
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactOutOptimization {
    pub allocation: ExactOutAllocation,
    /// False when allocation is only a mathematical input to a shared executor.
    pub ordered_execution_available: bool,
    /// Ordered split bases for competing shared-pool execution templates.
    pub shared_split_candidates: Vec<ExactOutAllocation>,
    /// Best feasible single route by required input in this evaluated set.
    pub single_route_baseline: Option<ExactOutAllocation>,
    pub single_route_evaluations: usize,
    pub evaluations: usize,
    pub budget_exhausted: bool,
    /// Allocation work was cut by its own limit, independently of pricing or time.
    pub allocation_limit_hit: bool,
    pub refinement_deadline_hit: bool,
    pub grid_exhaustive: bool,
    pub used_independent_grid: bool,
    pub independent_grid_evaluations: usize,
    /// Proof of the retained-scope required input when it ended refinement.
    pub attained_amount_bound: Option<Bound>,
    pub off_grid_evaluations: usize,
    pub off_grid_pending: usize,
    pub selected_outside_grid: bool,
}

/// The budget is a pull limit; unused budget is not a transferred/refunded asset.
pub fn evaluate_allocation(
    pools: &[Pool],
    proposals: &[ExactOutProposal],
    output: &Amount,
    max_input: &Amount,
    funds: Funds<'_>,
) -> Result<ExactOutAllocation> {
    evaluate_allocation_context(pools, proposals, output, max_input, Some(funds))
}

fn evaluate_allocation_context(
    pools: &[Pool],
    proposals: &[ExactOutProposal],
    output: &Amount,
    max_input: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<ExactOutAllocation> {
    match evaluate_allocation_candidate_prepared(pools, proposals, output, max_input, funds, None)? {
        AllocationEvaluation::Affordable(allocation) => Ok(allocation),
        AllocationEvaluation::OverBudget(_) => Err(err("EXACT_OUT_MAX_INPUT")),
    }
}

#[derive(Debug)]
enum AllocationEvaluation {
    Affordable(ExactOutAllocation),
    OverBudget(ExactOutAllocation),
}

fn evaluate_allocation_candidate_prepared(
    pools: &[Pool],
    proposals: &[ExactOutProposal],
    output: &Amount,
    max_input: &Amount,
    funds: Option<Funds<'_>>,
    prepared: Option<&PreparedExactOutSnapshot>,
) -> Result<AllocationEvaluation> {
    let solana = pools
        .first()
        .is_some_and(|p| p.chain_key.starts_with("solana:"));
    if solana && (output.0.bits() > 64 || max_input.0.bits() > 64) {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    if proposals.is_empty()
        || output.0.is_zero()
        || output.0.bits() > 256
        || max_input.0.bits() > 256
    {
        return Err(err("EXACT_OUT_INVALID_ALLOCATION"));
    }
    let mut state = prepared.map_or_else(
        || pools.iter().map(|p| (p.pool_id.clone(), p.clone())).collect(),
        |snapshot| {
            snapshot.scope_for_paths(
                proposals.iter().map(|proposal| proposal.edges.as_slice()),
            )
        },
    );
    if prepared.is_none() && state.len() != pools.len() {
        return Err(err("DUPLICATE_PHYSICAL_POOL"));
    }
    if prepared.is_none() {
        xone_domain::validate_pool_dependencies(pools.iter())?;
    }
    let family = if funds.is_some() && proposals.len() > 1 {
        if proposals.iter().flat_map(|p| &p.edges).any(|edge| edge.protocol == xone_domain::trident::PROFILE) {
            return Err(err("TRIDENT_EXECUTION_ALLOCATION"));
        }
        let family_of = |proposal: &ExactOutProposal| {
            split_family(&proposal.edges, true, |id| state.get(id))
        };
        common_family(proposals.iter().map(family_of))
            .ok_or_else(|| err("EXACT_OUT_INCOMPATIBLE_SPLIT"))?
    } else {
        SplitFamily::General
    };
    let lm_split = funds.filter(|_| {
        proposals.len() > 1
            && xone_routing::exact_out::uses_bsc_lm_paths(proposals.iter().map(|p| p.edges.as_slice()))
    });
    let slipstream_split = funds.filter(|_| {
        proposals.len() > 1
            && pools.first().is_some_and(|p| p.chain_key == "evm:8453")
            && xone_routing::exact_out::uses_base_slipstream_paths(
                proposals.iter().map(|p| p.edges.as_slice())
            )
    });
    let lfj_split = funds.filter(|_| {
        proposals.len() > 1
            && pools.first().is_some_and(|p| p.chain_key == "evm:43114")
            && xone_routing::exact_out::uses_avalanche_lfj_paths(
                proposals.iter().map(|p| p.edges.as_slice())
            )
    });
    let pair_chain = match family {
        _ if lm_split.is_some() => Some("evm:56".to_owned()),
        _ if slipstream_split.is_some() => Some("evm:8453".to_owned()),
        _ if lfj_split.is_some() => Some("evm:43114".to_owned()),
        SplitFamily::General | SplitFamily::DeployedV3(_) => None,
        SplitFamily::PancakeV2 => Some("evm:56".to_owned()),
        SplitFamily::Volatile { chain, .. } => Some(chain.to_owned()),
    };
    if let Some(funds) = lm_split {
        xone_routing::exact_out::validate_bsc_lm_combination(
            &state, proposals.iter().flat_map(|p| &p.edges), funds,
        )?;
    } else if let Some(funds) = slipstream_split {
        xone_routing::exact_out::validate_base_slipstream_combination(
            &state, proposals.iter().flat_map(|p| &p.edges), funds,
        )?;
    } else if let Some(funds) = lfj_split {
        xone_routing::exact_out::validate_avalanche_lfj_combination(
            &state, proposals.iter().flat_map(|p| &p.edges), funds,
        )?;
    } else if let Some(chain) = pair_chain.as_deref() {
        // Replay checks each path's block. Also bind disjoint paths to one bank.
        let mut bank = None;
        let mut timestamp = None;
        let mut fee_pools = BTreeMap::new();
        for edge in proposals.iter().flat_map(|proposal| &proposal.edges) {
            let pool = state.get(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
            if let Some(v3) = &pool.v3 {
                let key = (&pool.token0, &pool.token1, pool.fee_numerator);
                if fee_pools.insert(key, &pool.pool_id).is_some_and(|id| id != &pool.pool_id) {
                    return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
                }
                if let Some(oracle) = &v3.oracle {
                    if *timestamp.get_or_insert(oracle.bank_unix_timestamp) != oracle.bank_unix_timestamp {
                        return Err(err("V3_ORACLE_SNAPSHOT_BANK"));
                    }
                }
                continue;
            }
            if chain != "evm:56" {
                continue;
            }
            let swap = pool.v2.as_ref().and_then(|pair| pair.swap.as_ref())
                .ok_or_else(|| err("V2_SWAP_STATE_REQUIRED"))?;
            let key = (swap.bank_block_number, &swap.bank_block_hash, swap.bank_unix_timestamp);
            if *bank.get_or_insert(key) != key
                || *timestamp.get_or_insert(swap.bank_unix_timestamp) != swap.bank_unix_timestamp
            {
                return Err(err("V2_SWAP_SNAPSHOT_BANK"));
            }
        }
    }
    let (
        mut routes,
        mut input,
        mut delivered,
        mut targeted,
        mut tokens,
    ): (
        Vec<ExactOutPathQuote>,
        BigUint,
        BigUint,
        BigUint,
        Option<(String, String)>,
    ) = (
        Vec::new(),
        BigUint::zero(),
        BigUint::zero(),
        BigUint::zero(),
        None,
    );
    for proposal in proposals {
        if proposal.amount_out.0.is_zero() {
            return Err(err("EXACT_OUT_ZERO_OUTPUT"));
        }
        if !routes.is_empty()
            && proposal.edges.iter().any(|edge| {
                state
                    .get(&edge.pool_id)
                    .is_some_and(curve_ng_uses_external_state)
            })
        {
            return Err(err("EXACT_OUT_CURVE_NG_EXTERNAL_STATE_ORDER"));
        }
        let (quote, next_state) = if let Some(snapshot) = prepared {
            snapshot.replay_owned(state, &proposal.edges, &proposal.amount_out, funds)?
        } else {
            evaluate_path_owned(state, &proposal.edges, &proposal.amount_out, funds)?
        };
        state = next_state;
        let pair = (
            quote
                .tokens
                .first()
                .cloned()
                .ok_or_else(|| err("INVALID_PATH"))?,
            quote
                .tokens
                .last()
                .cloned()
                .ok_or_else(|| err("INVALID_PATH"))?,
        );
        if tokens.as_ref().is_some_and(|previous| previous != &pair) {
            return Err(err("ALLOCATION_TOKEN_MISMATCH"));
        }
        tokens = Some(pair);
        input += &quote.amount_in.0;
        if quote.output_target() != &proposal.amount_out
            || quote.amount_out.0 < proposal.amount_out.0
        {
            return Err(err("EXACT_OUT_TARGET_NOT_CONSERVED"));
        }
        targeted += &proposal.amount_out.0;
        delivered += &quote.amount_out.0;
        if solana && delivered.bits() > 64 {
            return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
        }
        if input.bits() > 256 || delivered.bits() > 256 || targeted.bits() > 256 {
            return Err(err("EXACT_OUT_UINT256_OVERFLOW"));
        }
        routes.push(quote);
    }
    if let Some(chain) = pair_chain {
        validate_pair_split(&chain, &routes)?;
        if let Some(funds) = funds {
            if routes.iter().flat_map(|r| &r.tokens).any(|token| {
                token.eq_ignore_ascii_case(funds.sender) || token.eq_ignore_ascii_case(funds.recipient)
            }) {
                return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
            }
        }
    }
    if targeted != output.0 || delivered < targeted {
        return Err(err("EXACT_OUT_TARGET_NOT_CONSERVED"));
    }
    let over_budget = input > max_input.0;
    let unused = if over_budget { BigUint::zero() } else { &max_input.0 - &input };
    let allocation = ExactOutAllocation {
        required_input: Amount::checked(input.clone())?,
        target_output: output.clone(),
        gross_buy_amount: (delivered != output.0).then_some(Amount(delivered)),
        input_budget: max_input.clone(),
        unused_input_budget: Amount::checked(unused)?,
        routes,
    };
    // A split can combine surplus from several routes in the same token.
    // Validate the published total before the candidate can win the search.
    let intermediate = allocation
        .intermediate_surplus()
        .map_err(|_| err("EXACT_OUT_INTERMEDIATE_SURPLUS_OVERFLOW"))?;
    if solana && intermediate.values().any(|amount| amount.0.bits() > 64) {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    Ok(if over_budget {
        AllocationEvaluation::OverBudget(allocation)
    } else {
        AllocationEvaluation::Affordable(allocation)
    })
}

/// V3-only paths can join General or a compatible pair deployment. They must
/// never bridge two otherwise incompatible pair deployments in one plan.
fn common_family<'a>(
    families: impl Iterator<Item = Option<SplitFamily<'a>>>,
) -> Option<SplitFamily<'a>> {
    let mut selected = None;
    for family in families {
        let family = family?;
        if let Some(previous) = selected {
            if !family.compatible(previous) {
                return None;
            }
            if matches!(family, SplitFamily::DeployedV3(_)) {
                continue;
            }
        }
        selected = Some(family);
    }
    selected
}

/// V2 has one pair per token set. V3 has one pool per fee tier, checked
/// against the snapshot at replay since route edges do not carry fees.
pub fn validate_pair_split(chain: &str, routes: &[ExactOutPathQuote]) -> Result<()> {
    use xone_domain::lfj::PROFILE as LFJ;
    use xone_domain::slipstream_context::PROFILE as SLIPSTREAM;
    use xone_routing::exact_out::{
        avalanche_lfj_deployment_address, avalanche_lfj_path,
        base_slipstream_deployment_address, BASE_SLIPSTREAM_FACTORY,
        deployed_v3_path, funded_mixed_pair_v3_path, funded_pancake_path, funded_volatile_path,
        mixed_pair_v3_factories, single_pair_profile, volatile_deployment,
    };
    let (factory, v3) = mixed_pair_v3_factories(chain)
        .ok_or_else(|| err("EXACT_OUT_INVALID_PAIR_SPLIT"))?;
    let implementation = volatile_deployment(chain).map(|(_, address)| address);
    let has_v3 = routes.iter().flat_map(|route| &route.edges)
        .any(|edge| !single_pair_profile(chain, &edge.protocol));
    let has_slipstream = routes.iter().flat_map(|route| &route.edges)
        .any(|edge| edge.protocol == SLIPSTREAM);
    let invalid = |address: &str| {
        address == xone_domain::singleton::ZERO_ADDRESS || address == factory
            || (has_v3 && address == v3) || Some(address) == implementation
            || (has_slipstream && base_slipstream_deployment_address(address))
            || (chain == "evm:43114" && avalanche_lfj_deployment_address(address))
    };
    let mut paths = BTreeSet::new();
    let mut pairs = BTreeMap::new();
    let mut ids = BTreeMap::new();
    let mut tokens = BTreeSet::<&String>::new();
    for route in routes {
        let expected = if chain == "evm:43114" && avalanche_lfj_path(&route.edges) {
            if route.edges.iter().all(|e| e.protocol == LFJ) {
                factory
            } else if route.edges.iter().any(|e| e.protocol == LFJ) {
                ""
            } else {
                v3
            }
        } else if funded_mixed_pair_v3_path(chain, &route.edges) {
            ""
        } else if deployed_v3_path(chain, &route.edges) {
            if route.edges.iter().all(|e| e.protocol == SLIPSTREAM) {
                BASE_SLIPSTREAM_FACTORY
            } else if route.edges.iter().any(|e| e.protocol == SLIPSTREAM) {
                ""
            } else {
                v3
            }
        } else if funded_volatile_path(chain, &route.edges) || funded_pancake_path(chain, &route.edges) {
            factory
        } else {
            return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
        };
        if route.factory != expected
            || route.tokens.len() != route.edges.len() + 1
            || route.tokens.iter().any(|token| invalid(token))
            || !paths.insert(route.edges.iter().map(|edge| &edge.pool_id).collect::<Vec<_>>())
        {
            return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
        }
        tokens.extend(route.tokens.iter());
        for (edge, hop) in route.edges.iter().zip(route.tokens.windows(2)) {
            let pair = if edge.zero_for_one { (&hop[0], &hop[1]) } else { (&hop[1], &hop[0]) };
            let identity = (pair, &edge.protocol);
            if pair.0 == pair.1 || (edge.protocol != LFJ && pair.0 > pair.1)
                || edge.to != hop[1] || invalid(&edge.pool_id)
                || (single_pair_profile(chain, &edge.protocol)
                    && pairs.insert(pair, &edge.pool_id).is_some_and(|id| id != &edge.pool_id))
                || ids.insert(&edge.pool_id, identity).is_some_and(|old| old != identity)
            {
                return Err(err("EXACT_OUT_INVALID_PAIR_SPLIT"));
            }
        }
    }
    if ids.keys().any(|id| tokens.contains(*id)) {
        return Err(err("EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"));
    }
    Ok(())
}
#[derive(Clone)]
struct OverBudgetSplit {
    required_input: Amount,
    shares: Vec<(usize, BigUint)>,
}

#[derive(Clone, Copy, PartialEq)]
enum SplitPricing {
    InOrder,
    SharedOverBudget,
    LowerInputFirst,
}

struct Solver<'a, 's, 'e> {
    pools: &'a [Pool],
    paths: &'a [ExactOutPathQuote],
    primary_count: usize,
    requires_first_route: Vec<bool>,
    can_split: Vec<bool>,
    family: Vec<Option<SplitFamily<'a>>>,
    output: &'a Amount,
    boundaries: Vec<BigUint>,
    max_input: &'a Amount,
    funds: Option<Funds<'a>>,
    limits: OptimizationLimits,
    execution: AllocationExecution<'a>,
    prepared: Option<&'a PreparedExactOutSnapshot>,
    prepared_error: Option<xone_domain::Error>,
    evaluations: usize,
    off_grid_evaluations: usize,
    best: Option<ExactOutAllocation>,
    best_splits: SplitLeaders<ExactOutAllocation>,
    shared_splits: SplitLeaders<ExactOutAllocation>,
    over_budget_shared_splits: Option<SplitLeaders<ExactOutAllocation>>,
    over_budget_splits: SplitLeaders<OverBudgetSplit>,
    single_route_baseline: Option<ExactOutAllocation>,
    exhausted: bool,
    over_budget: bool,
    repricing_limit_hit: bool,
    scorer: Option<&'s mut Scorer<'e, ExactOutAllocation>>,
}

fn split_requirements<'a, 'p>(
    pools: &'p [Pool],
    paths: impl IntoIterator<Item = &'a [Edge]>,
    funded: bool,
) -> (Vec<bool>, Vec<Option<SplitFamily<'p>>>) {
    let external_state_pools = pools
        .iter()
        .filter(|pool| curve_ng_uses_external_state(pool))
        .map(|pool| pool.pool_id.as_str())
        .collect::<BTreeSet<_>>();
    let mut by_id = None;
    paths
        .into_iter()
        .map(|path| {
            let first = path.iter().any(|edge| external_state_pools.contains(edge.pool_id.as_str()));
            let family = split_family(path, funded, |id| {
                by_id.get_or_insert_with(|| pools.iter()
                    .map(|pool| (pool.pool_id.as_str(), pool))
                    .collect::<BTreeMap<_, _>>()).get(id).copied()
            });
            (first, family)
        })
        .unzip()
}

/// Count grid plans that satisfy the ExactOut settlement ordering constraint.
pub fn ordered_grid_plan_count<'a>(
    pools: &[Pool],
    paths: impl IntoIterator<Item = &'a [Edge]>,
    amount: &Amount,
    limits: OptimizationLimits,
) -> (usize, bool) {
    let (count, exact, _) = ordered_grid_scope(pools, paths, amount, limits);
    (count, exact)
}

/// Return the grid count and the split limit before imposing grid widths.
pub fn ordered_grid_scope<'a>(
    pools: &[Pool],
    paths: impl IntoIterator<Item = &'a [Edge]>,
    amount: &Amount,
    limits: OptimizationLimits,
) -> (usize, bool, usize) {
    ordered_grid_scope_with_funds(pools, paths, amount, limits, false)
}

pub fn ordered_grid_scope_with_funds<'a>(
    pools: &[Pool],
    paths: impl IntoIterator<Item = &'a [Edge]>,
    amount: &Amount,
    limits: OptimizationLimits,
    funded: bool,
) -> (usize, bool, usize) {
    let (requirements, families) = split_requirements(pools, paths, funded);
    grid_scope(&families, &requirements, amount, limits)
}

fn grid_scope(
    families: &[Option<SplitFamily<'_>>],
    requirements: &[bool],
    amount: &Amount,
    limits: OptimizationLimits,
) -> (usize, bool, usize) {
    let mut count = families.len();
    let mut splits = usize::from(count > 0);
    for family in split_families(families) {
        let candidates = families.iter().zip(requirements).filter(|(f, _)| family.accepts(**f));
        let paths = candidates.clone().count();
        let v3 = candidates.clone().filter(|(f, _)| matches!(f, Some(SplitFamily::DeployedV3(_)))).count();
        let first_only = candidates.filter(|(_, required)| **required).count();
        let limit = settlement_split_limit(limits, amount, paths, first_only);
        splits = splits.max(limit);
        let proposals = |n, first| proposal_count(
            n, first, limits.distinct_parts(amount), limit, limits.max_evaluations,
        );
        let total = proposals(paths, first_only);
        // Pure V3 splits already belong to General, even if the same V3
        // paths can join multiple distinct deployments. Never subtract two
        // capped counts: a single overflowing family already proves truncation.
        if total > limits.max_evaluations {
            count = total;
        } else {
            let duplicate = if family == SplitFamily::General { 0 }
                else { proposals(v3, 0).saturating_sub(v3) };
            count = count.saturating_add(total.saturating_sub(paths + duplicate));
        }
    }
    count = count.min(limits.max_evaluations.saturating_add(1));
    (count, count <= limits.max_evaluations, splits)
}

/// Preserve candidate ranking across settlement families and discard families
/// with no possible split before bounded seed or integer enumeration.
fn split_families<'a>(families: &[Option<SplitFamily<'a>>]) -> Vec<SplitFamily<'a>> {
    let mut result = Vec::new();
    for family in families.iter().flatten().copied().map(SplitFamily::group) {
        if !result.contains(&family) && families.iter().filter(|&&f| family.accepts(f)).count() > 1 {
            result.push(family);
        }
    }
    result
}

fn settlement_split_limit(
    limits: OptimizationLimits,
    amount: &Amount,
    paths: usize,
    first_only: usize,
) -> usize {
    // At most one route may require the first execution position.
    limits.off_grid_split_limit(amount, paths).min(paths - first_only + 1)
}

impl Solver<'_, '_, '_> {
    fn has_proposal(&self) -> bool {
        self.best.is_some()
            || self.shared_splits.iter().next().is_some()
            || self.over_budget_shared_splits.as_ref().is_some_and(|leaders| leaders.iter().next().is_some())
    }

    fn check(&self) -> Result<()> {
        self.execution.check(self.has_proposal())
    }

    fn order_split(&self, plan: &mut [(usize, BigUint)]) -> bool {
        self.order_with_first_route(plan, |(path, _)| *path)
    }

    fn compatible_prefix(&self, prefix: &[(usize, usize)], index: usize) -> bool {
        common_family(prefix.iter().map(|&(i, _)| self.family[i])
            .chain(std::iter::once(self.family[index]))).is_some()
    }

    fn order_with_first_route<T>(&self, plan: &mut [T], path: impl Fn(&T) -> usize) -> bool {
        if plan.len() > 1 && common_family(plan.iter().map(|leg| self.family[path(leg)])).is_none() {
            return false;
        }
        let mut required = plan
            .iter()
            .enumerate()
            .filter(|(_, route)| self.requires_first_route[path(route)]);
        if let Some((position, _)) = required.next() {
            if required.next().is_some() {
                return false;
            }
            plan[..=position].rotate_right(1);
        }
        true
    }
    fn evaluate(
        &mut self,
        proposals: &[ExactOutProposal],
        target: &Amount,
    ) -> Result<Option<ExactOutAllocation>> {
        let replay = self.replay_candidate(proposals, target)?;
        self.offer_replay(proposals, target == self.output, replay)
    }

    fn offer_replay(
        &mut self,
        proposals: &[ExactOutProposal],
        complete: bool,
        replay: Option<AllocationEvaluation>,
    ) -> Result<Option<ExactOutAllocation>> {
        match replay {
            Some(AllocationEvaluation::Affordable(candidate)) if !complete => Ok(Some(candidate)),
            Some(AllocationEvaluation::Affordable(candidate)) => {
                self.offer_affordable(candidate)?;
                Ok(None)
            }
            Some(AllocationEvaluation::OverBudget(candidate)) if complete => {
                self.over_budget = true;
                if proposals.len() > 1 && self.execution.refinement_until.is_some() {
                    self.keep_over_budget_split(proposals, candidate)?;
                }
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    fn offer_affordable(&mut self, candidate: ExactOutAllocation) -> Result<()> {
        if self.candidate_admitted(&candidate)? {
            if candidate.routes.len() == 1
                && self
                    .single_route_baseline
                    .as_ref()
                    .is_none_or(|old| Self::improves(&candidate, old))
            {
                self.single_route_baseline = Some(candidate.clone());
            }
            self.keep_best(candidate);
        }
        Ok(())
    }

    fn replay_candidate(
        &mut self,
        proposals: &[ExactOutProposal],
        target: &Amount,
    ) -> Result<Option<AllocationEvaluation>> {
        self.check()?;
        if self.evaluations >= self.limits.max_evaluations {
            self.exhausted = true;
            return Ok(None);
        }
        self.evaluations += 1;
        if self.prepared_error.is_some() {
            return Ok(None);
        }
        match evaluate_allocation_candidate_prepared(
            self.pools,
            proposals,
            target,
            self.max_input,
            self.funds,
            self.prepared,
        ) {
            Ok(candidate) => Ok(Some(candidate)),
            Err(error) if matches!(error.0.as_str(), "TRAVERSAL_BUDGET_EXHAUSTED" | "BUDGET_EXHAUSTED") => {
                Err(error)
            }
            Err(e) => {
                self.repricing_limit_hit |= e.0 == SHARED_CURVE_REPRICING_LIMIT;
                Ok(None)
            }
        }
    }

    fn keep_over_budget_split(
        &mut self,
        proposals: &[ExactOutProposal],
        candidate: ExactOutAllocation,
    ) -> Result<()> {
        let shares = proposals.iter().map(|route| {
            let index = self.paths.iter().position(|path| path.edges == route.edges)
                .ok_or_else(|| err("EXACT_OUT_REFINEMENT_PATH_MISSING"))?;
            Ok((index, route.amount_out.0.clone()))
        }).collect::<Result<Vec<_>>>()?;
        self.over_budget_splits.consider(
            &OverBudgetSplit { required_input: candidate.required_input.clone(), shares },
            |candidate, previous| previous.required_input.cmp(&candidate.required_input),
            |left, right| left.shares.iter().map(|(path, _)| path)
                .eq(right.shares.iter().map(|(path, _)| path)),
        );
        if let Some(leaders) = self.over_budget_shared_splits.as_mut() {
            if candidate.gross_buy_amount.is_none()
                && crate::shared_v2::shares_pool(candidate.routes.iter().map(|route| route.edges.as_slice()))
            {
                leaders.consider(&candidate, Candidate::compare_raw, Candidate::same_split_topology);
            }
        }
        Ok(())
    }

    fn candidate_admitted(&mut self, candidate: &ExactOutAllocation) -> Result<bool> {
        let has_supplement = self.has_supplement(candidate);
        let admission = if let Some(scorer) = &mut self.scorer {
            let unavailable = scorer.unavailable_count();
            let admission = scorer.consider(candidate)?;
            self.execution.check_deadline()?;
            if has_supplement && scorer.unavailable_count() > unavailable {
                scorer.mark_supplement_unavailable();
                return Ok(false);
            }
            admission
        } else {
            Admission::Ordered
        };
        if admission != Admission::Rejected && self.execution.refinement_until.is_some() && candidate.routes.len() > 1
            && crate::shared_v2::shares_pool(candidate.routes.iter().map(|route| route.edges.as_slice())) {
            // Shared replay validates the joint execution on its own scope.
            self.shared_splits.consider(
                candidate,
                Candidate::compare_raw,
                Candidate::same_split_topology,
            );
        }
        Ok(admission == Admission::Ordered)
    }

    fn has_supplement(&self, allocation: &ExactOutAllocation) -> bool {
        self.primary_count < self.paths.len() && allocation.routes.iter().any(|route| {
            self.paths[self.primary_count..]
                .iter()
                .any(|path| path.edges == route.edges)
        })
    }

    fn evaluate_grid_plan(
        &mut self,
        plan: &[(usize, usize)],
    ) -> Result<Option<ExactOutAllocation>> {
        if plan.iter().skip(1).any(|&(path, _)| self.requires_first_route[path]) {
            return Ok(None);
        }
        let Some((proposals, target)) = self.grid_proposals(plan)? else {
            return Ok(None);
        };
        self.evaluate(&proposals, &target)
    }

    fn grid_proposals(
        &self,
        plan: &[(usize, usize)],
    ) -> Result<Option<(Vec<ExactOutProposal>, Amount)>> {
        let mut start = 0;
        let mut proposals = Vec::with_capacity(plan.len());
        for &(path, end) in plan {
            let amount = &self.boundaries[end] - &self.boundaries[start];
            if amount.is_zero() {
                return Ok(None);
            }
            proposals.push(ExactOutProposal {
                edges: self.paths[path].edges.clone(),
                amount_out: Amount::checked(amount)?,
            });
            start = end;
        }
        let target = Amount::checked(self.boundaries[start].clone())?;
        Ok(Some((proposals, target)))
    }

    fn seed_fee_topologies(
        &mut self,
        count: usize,
        grid_splits: usize,
        completed: &mut GridReplays,
    ) -> Result<usize> {
        if grid_splits < 2 {
            return Ok(0);
        }
        let Some((probe_limit, fee_limit)) = self.scorer.as_ref().and_then(|scorer| {
            scorer.fee_topology_limits(count, self.evaluations, self.limits.max_evaluations)
        }) else {
            return Ok(0);
        };
        let deadline = fee_probe_deadline(self.execution.refinement_until);
        let plans = balanced_fee_plans(
            &self.can_split,
            self.limits.parts,
            grid_splits,
            probe_limit,
            |paths| self.order_with_first_route(paths, |path| *path),
            || {
                self.check()?;
                Ok(deadline.is_none_or(|until| Instant::now() < until))
            },
        )?;
        let before = self.evaluations;
        let mut seeds = Vec::new();
        for plan in plans {
            self.check()?;
            if deadline.is_some_and(|until| Instant::now() >= until) {
                break;
            }
            if !completed.contains(&plan) {
                let Some((proposals, target)) = self.grid_proposals(&plan)? else {
                    continue;
                };
                let evaluation = self.evaluations;
                let replay = self.replay_candidate(&proposals, &target);
                if let Some(scorer) = &mut self.scorer {
                    scorer.fee_topology_probes += self.evaluations - evaluation;
                }
                if let Some(AllocationEvaluation::Affordable(allocation)) = replay? {
                    seeds.push((plan, allocation));
                }
            }
        }
        let probes = self.evaluations - before;
        let mut offered = 0;
        for (plan, allocation) in select_fee_topologies(seeds, fee_limit) {
            self.check()?;
            if let Some(scorer) = &mut self.scorer {
                scorer.fee_topology_candidates += 1;
            }
            self.offer_affordable(allocation)?;
            completed.insert(&plan);
            offered += 1;
        }
        Ok(probes - offered)
    }

    fn attained_bound(&self) -> Result<Option<Bound>> {
        let Some(best) = &self.best else {
            return Ok(None);
        };
        Ok(self
            .execution
            .attained_bound(
                self.pools,
                self.paths.iter().map(|path| path.edges.as_slice()),
                Objective::ExactOut {
                    output: self.output,
                    selected_input: &best.required_input,
                },
            )?
            .filter(Bound::has_strict_delivery))
    }

    fn off_grid_candidates(&self) -> Result<Vec<Vec<(usize, BigUint)>>> {
        self.check()?;
        let mut candidates = Vec::new();
        for family in split_families(&self.family) {
            candidates.extend(off_grid_proposals(
                self.pools,
                self.paths.iter().enumerate().filter_map(|(index, path)| {
                    family.accepts(self.family[index]).then_some((index, path.edges.as_slice()))
                }),
                self.output,
                self.limits,
                Quantity::Output,
                || self.check().is_ok(),
            ));
        }
        candidates.retain_mut(|plan| self.order_split(plan));
        let mut unique = BTreeSet::new();
        candidates.retain(|plan| unique.insert(plan.clone()));
        self.check()?;
        Ok(candidates)
    }

    fn evaluate_off_grid(
        &mut self,
        candidates: &mut std::vec::IntoIter<Vec<(usize, BigUint)>>,
        evaluation_limit: usize,
    ) -> Result<()> {
        self.evaluate_integer_candidates(candidates, evaluation_limit, None)
    }

    fn evaluate_integer_candidates(
        &mut self,
        candidates: &mut std::vec::IntoIter<Vec<(usize, BigUint)>>,
        evaluation_limit: usize,
        mut grid_replays: Option<&mut GridReplays>,
    ) -> Result<()> {
        while self.evaluations < evaluation_limit {
            let Some(candidate) = candidates.as_slice().first() else {
                break;
            };
            let grid_plan = grid_replays.as_ref().and_then(|_| {
                capacity_grid_plan(self.output, self.limits.parts, candidate)
            });
            if grid_plan.as_ref().is_some_and(|plan| {
                grid_replays.as_ref().is_some_and(|completed| completed.contains(plan))
            }) {
                candidates.next();
                continue;
            }
            let proposals = candidate
                .iter()
                .map(|(index, output)| {
                    Ok(ExactOutProposal {
                        edges: self.paths[*index].edges.clone(),
                        amount_out: Amount::checked(output.clone())?,
                    })
                })
                .collect::<Result<Vec<_>>>()?;
            let before = self.evaluations;
            let result = self.evaluate(&proposals, self.output);
            if self.evaluations != before && grid_plan.is_none() {
                self.off_grid_evaluations += 1;
            }
            result?;
            if self.evaluations != before {
                if let Some((completed, plan)) = grid_replays.as_deref_mut().zip(grid_plan) {
                    completed.insert(&plan);
                }
            }
            candidates.next();
        }
        Ok(())
    }

    fn local_off_grid_center(
        &self,
        finished: &BTreeSet<Vec<usize>>,
    ) -> Result<Option<Vec<(usize, BigUint)>>> {
        let leaders = self
            .scorer
            .iter()
            .flat_map(|scorer| scorer.priced_splits())
            .chain(self.best_splits.iter())
            .chain(self.shared_splits.iter().filter(|_| {
                self.best.is_none() || self.scorer.as_ref().is_some_and(|scorer| scorer.had_interruption())
            }));
        for best in leaders {
            self.check()?;
            let plan = best.routes.iter().map(|route| {
                let index = self.paths.iter().position(|path| path.edges == route.edges)
                    .ok_or_else(|| err("EXACT_OUT_REFINEMENT_PATH_MISSING"))?;
                Ok((index, route.output_target().0.clone()))
            }).collect::<Result<Vec<_>>>()?;
            if !finished.contains(&split_topology(&plan)) {
                return Ok(Some(plan));
            }
        }
        // An unaffordable split can seed integer allocation refinement only.
        // Every neighbor must pass the original input cap before admission.
        for seed in self.over_budget_splits.iter() {
            self.check()?;
            if !finished.contains(&split_topology(&seed.shares)) {
                return Ok(Some(seed.shares.clone()));
            }
        }
        Ok(None)
    }

    fn keep_best(&mut self, candidate: ExactOutAllocation) {
        if self.execution.refinement_until.is_some()
            && candidate.routes.len() > 1
        {
            self.best_splits.consider(
                &candidate,
                Candidate::compare_raw,
                Candidate::same_split_topology,
            );
        }
        if self
            .best
            .as_ref()
            .is_none_or(|old| Self::improves(&candidate, old))
        {
            self.best = Some(candidate);
        }
    }

    fn improves(candidate: &ExactOutAllocation, old: &ExactOutAllocation) -> bool {
        candidate.required_input < old.required_input
            || (candidate.required_input == old.required_input
                && (candidate.gross_output() > old.gross_output()
                    || (candidate.gross_output() == old.gross_output()
                        && candidate.routes.len() < old.routes.len())))
    }

    /// Retain alternative prefixes when their settlement amounts leave
    /// different room for the remaining independent shards.
    fn independent_grid(
        &mut self,
        splits: usize,
        indices: &[usize],
        evaluation_end: usize,
        completed: &mut GridReplays,
    ) -> Result<bool> {
        struct ShardQuote {
            input: Amount,
            gross: Amount,
            surplus: BTreeMap<String, Amount>,
        }
        let Some(snapshot) = self.prepared else {
            return self.prepared_error.clone().map_or(Ok(false), Err);
        };
        let output_bits = if self.pools.first().is_some_and(|pool| pool.chain_key.starts_with("solana:")) { 64 } else { 256 };
        let has_proposal = self.has_proposal();
        let parts = self.limits.parts;
        let boundaries = &self.boundaries;
        let width = parts + 1;
        let count = 1usize << indices.len();
        let splits = splits.min(indices.len());
        let mut cells = vec![Vec::<GridPrefix>::new(); count * width];
        cells[0].push(GridPrefix {
            input: BigUint::zero(),
            gross: BigUint::zero(),
            surplus: BTreeMap::new(),
            key: 0,
            previous: None,
        });
        let mut quotes = BTreeMap::<(usize, BigUint), Option<ShardQuote>>::new();
        let mut scopes = BTreeMap::<
            usize,
            (BTreeMap<String, Pool>, BTreeMap<String, String>),
        >::new();
        let admission = self.scorer.is_some();
        let replay_limit = independent_grid_replay_limit(
            evaluation_end.saturating_sub(self.evaluations),
            admission,
        );
        let mut completions = Vec::<(usize, GridPrefix)>::with_capacity(replay_limit);
        let mut cheapest_over_budget: Option<GridPrefix> = None;
        let mut needs_ordered_replay = false;
        let mut probe_traversal_stopped = false;
        let mut grid_evaluation_limit = false;
        let mut input_pruned = false;
        let (refinement, grid_traversal_exhausted) = super::with_grid_traversal_budget(|| {
            // Every transition sets a new bit. Once a mask is visited,
            // its prefix indices stay stable for winner reconstruction.
            for mask in 0..count {
                let used_routes = mask.count_ones() as usize;
                if used_routes >= splits {
                    continue;
                }
                for slot in 0..parts * EXACT_OUT_GRID_PREFIXES_PER_CELL {
                    let used = slot / EXACT_OUT_GRID_PREFIXES_PER_CELL;
                    let variant = slot % EXACT_OUT_GRID_PREFIXES_PER_CELL;
                    let Some(current) = cells[mask * width + used].get(variant) else {
                        continue;
                    };
                    // Every additional shard consumes positive input. Once a
                    // feasible completion exists, a prefix already at the cap
                    // cannot improve it or change the no-solution diagnosis.
                    if (self.best.is_some() || !completions.is_empty())
                        && current.input >= self.max_input.0
                    {
                        continue;
                    }
                    self.execution
                        .check(has_proposal || (self.scorer.is_none() && !completions.is_empty()))?;
                    let current = current.clone();
                    for (bit, &index) in indices.iter().enumerate() {
                        if mask & (1 << bit) != 0 {
                            continue;
                        }
                        let path = &self.paths[index];
                        let first_end = if used_routes + 1 == splits {
                            parts
                        } else {
                            used + 1
                        };
                        for end in first_end..=parts {
                            if mask == 0 && end == parts {
                                continue; // Single routes use the separate seed budget.
                            }
                            let target = &boundaries[end] - &boundaries[used];
                            if target.is_zero() {
                                continue;
                            }
                            let quote = match quotes.entry((index, target.clone())) {
                                Entry::Occupied(entry) => entry.into_mut(),
                                Entry::Vacant(entry) => {
                                    if probe_traversal_stopped {
                                        // Finish combinations from the cache
                                        // and leave further probes to ordered replay.
                                        continue;
                                    }
                                    self.execution
                                        .check(has_proposal || (self.scorer.is_none() && !completions.is_empty()))?;
                                    let reserved_replays = if completions.is_empty() { 1 } else { replay_limit };
                                    if self.evaluations.saturating_add(reserved_replays) >= evaluation_end {
                                        grid_evaluation_limit = true;
                                        // Cached shard prices can still form a complete split.
                                        continue;
                                    }
                                    self.evaluations += 1;
                                    let target = Amount::checked(target)?;
                                    let (scoped, excluded) = scopes.entry(index).or_insert_with(|| {
                                        let scoped = snapshot.scope_for_paths(std::iter::once(
                                            path.edges.as_slice(),
                                        ));
                                        let excluded = snapshot.blocked_for_scope(&scoped);
                                        (scoped, excluded)
                                    });
                                    let scoped = scoped.clone();
                                    let quote = match snapshot
                                        .replay_owned_with_blocked(
                                            scoped,
                                            excluded,
                                            &path.edges,
                                            &target,
                                            self.funds,
                                        )
                                        .map(|(quote, _)| quote)
                                    {
                                        Ok(quote) => Some(quote),
                                        Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                                            probe_traversal_stopped = true;
                                            continue;
                                        }
                                        Err(error) if error.0 == "BUDGET_EXHAUSTED" => return Err(error),
                                        Err(_) => None,
                                    };
                                    let quote = quote.filter(|quote| quote.amount_out >= target);
                                    entry.insert(quote.map(|quote| ShardQuote {
                                        input: quote.amount_in,
                                        gross: quote.amount_out,
                                        surplus: quote.intermediate_surplus,
                                    }))
                                }
                            };
                            let Some(quote) = quote.as_ref() else {
                                continue;
                            };
                            let input = &current.input + &quote.input.0;
                            if input.bits() > 256 {
                                continue;
                            }
                            let gross = &current.gross + &quote.gross.0;
                            if gross.bits() > output_bits {
                                continue;
                            }
                            if input > self.max_input.0 && end != parts {
                                input_pruned = true;
                                continue;
                            }
                            let mut surplus = current.surplus.clone();
                            if quote.surplus.iter().any(|(token, amount)| {
                                let total = surplus.entry(token.clone()).or_insert_with(Amount::zero);
                                total.0 += &amount.0;
                                total.0.bits() > output_bits
                            }) {
                                continue;
                            }
                            let next_mask = mask | (1 << bit);
                            let position = next_mask * width + end;
                            let key = GridReplays::extend_key(current.key, index, end);
                            if end == parts && completed.contains_key(key) {
                                needs_ordered_replay |= admission;
                                continue;
                            }
                            let next = GridPrefix {
                                input,
                                gross,
                                surplus,
                                key,
                                previous: Some((mask, used, variant, index)),
                            };
                            if next.input > self.max_input.0 {
                                self.over_budget = true;
                                if self.execution.refinement_until.is_some()
                                    && cheapest_over_budget.as_ref().is_none_or(|old| next.quality(old).is_lt())
                                {
                                    cheapest_over_budget = Some(next);
                                }
                                continue;
                            }
                            if end == parts {
                                retain_grid_completion(
                                    &mut completions,
                                    (next_mask, next),
                                    replay_limit,
                                    |(left_mask, left), (right_mask, right)| {
                                        left.quality(right)
                                            .then_with(|| left_mask.count_ones().cmp(&right_mask.count_ones()))
                                    },
                                );
                                continue;
                            }
                            let cell = &mut cells[position];
                            if !admission {
                                if cell.iter().any(|old| old.dominates(&next)) {
                                    continue;
                                }
                                cell.retain(|old| !next.dominates(old));
                            }
                            let index = cell.partition_point(|old| !next.quality(old).is_lt());
                            cell.insert(index, next);
                            if cell.len() > EXACT_OUT_GRID_PREFIXES_PER_CELL {
                                cell.pop();
                                needs_ordered_replay = true;
                            }
                        }
                    }
                }
            }
            Ok(())
        });
        let refinement_cutoff = self.execution.finish(refinement)?;
        // A pruned prefix alone does not prove that a complete but
        // unaffordable allocation exists. Leave that case to ordered replay.
        let needs_input_check = input_pruned && completions.is_empty() && !self.over_budget;
        let expected = completions.iter().map(|(_, prefix)| prefix).chain(
            cheapest_over_budget.as_ref().filter(|_| completions.is_empty()),
        );
        for (attempt, expected) in expected.enumerate() {
            if self.evaluations >= evaluation_end {
                break;
            }
            if attempt != 0 {
                self.execution.check(has_proposal)?;
            }
            let boundaries = &self.boundaries;
            let mut end = parts;
            let mut prefix = expected;
            let mut proposals = Vec::new();
            let mut plan = Vec::new();
            while let Some((previous, used, previous_variant, path)) = prefix.previous {
                proposals.push(ExactOutProposal {
                    edges: self.paths[path].edges.clone(),
                    amount_out: Amount::checked(&boundaries[end] - &boundaries[used])?,
                });
                plan.push((path, end));
                end = used;
                prefix = &cells[previous * width + end][previous_variant];
            }
            proposals.reverse();
            plan.reverse();
            completed.insert(&plan);
            self.evaluations += 1;
            match evaluate_allocation_candidate_prepared(
                self.pools,
                &proposals,
                self.output,
                self.max_input,
                self.funds,
                self.prepared,
            )? {
                AllocationEvaluation::Affordable(allocation) => {
                    let actual_surplus = allocation.intermediate_surplus()?;
                    if allocation.required_input.0 != expected.input
                        || allocation.gross_output().0 != expected.gross
                        || !actual_surplus.iter().map(|(token, amount)| (*token, amount))
                            .eq(expected.surplus.iter().map(|(token, amount)| (token.as_str(), amount)))
                    {
                        return Err(err("EXACT_OUT_GRID_REPLAY_MISMATCH"));
                    }
                    if self.candidate_admitted(&allocation)? {
                        self.keep_best(allocation);
                        break;
                    }
                    needs_ordered_replay = true;
                }
                AllocationEvaluation::OverBudget(candidate) => {
                    if !completions.is_empty() || candidate.required_input.0 != expected.input {
                        return Err(err("EXACT_OUT_GRID_REPLAY_MISMATCH"));
                    }
                    self.keep_over_budget_split(&proposals, candidate)?;
                }
            }
        }
        if refinement_cutoff {
            return Err(err(REFINEMENT_CUTOFF));
        }
        // Neither local cap precludes ordered allocation with remaining work.
        Ok(!needs_ordered_replay
            && !probe_traversal_stopped
            && !needs_input_check
            && !grid_traversal_exhausted
            && !grid_evaluation_limit)
    }

    fn seed_shared_pair_orders(
        &mut self,
        completed: &mut GridReplays,
        seen: &mut BTreeSet<Vec<(usize, BigUint)>>,
    ) -> Result<()> {
        // Try both orders before expanding one route against every other
        // candidate. Keep most evaluations for the rest of the grid.
        let evaluation_end = self.evaluations + (self.limits.max_evaluations - self.evaluations) / 4;
        let parts = self.limits.parts;
        let pairs = shared_pool_pairs(
            self.pools,
            self.paths.iter().map(|path| path.edges.as_slice()),
            evaluation_end - self.evaluations,
            |left, right| self.can_split[left] && self.can_split[right]
                && common_family([self.family[left], self.family[right]].into_iter()).is_some()
                && !(self.requires_first_route[left] && self.requires_first_route[right]),
            || self.check(),
        )?;
        let refine = self.execution.refinement_until.is_some();
        for plan in balanced_shared_pair_plans(&pairs, self.output, parts, refine) {
            if self.evaluations >= evaluation_end {
                break;
            }
            self.check()?;
            if !self.requires_first_route[plan[1].0] && seen.insert(plan.clone()) {
                xone_protocol_math::work_budget::check_traversal_budget()?;
                self.evaluate_integer_candidates(
                    &mut vec![plan].into_iter(),
                    evaluation_end,
                    Some(completed),
                )?;
                xone_protocol_math::work_budget::check_traversal_budget()?;
            }
        }
        Ok(())
    }

    // Both orderings are members of this grid. Replay their mutations separately
    // and let the fee evaluator decide whether the second still needs pricing.
    fn offer_grid_pair(
        &mut self,
        plan: &[(usize, usize)],
        completed: &mut GridReplays,
    ) -> Result<bool> {
        let &[(a, mid), (b, end)] = plan else {
            return Ok(false);
        };
        let reverse = [(b, mid), (a, end)];
        if mid * 2 != end
            || self.requires_first_route[a]
            || self.evaluations + 2 > self.limits.max_evaluations
            || completed.contains(&reverse)
            || !crate::shared_v2::shares_pool(
                [a, b].into_iter().map(|i| self.paths[i].edges.as_slice()),
            )
        {
            return Ok(false);
        }
        let Some((first, target)) = self.grid_proposals(plan)? else {
            return Ok(false);
        };
        let Some((second, _)) = self.grid_proposals(&reverse)? else {
            return Ok(false);
        };
        let left = self.replay_candidate(&first, &target)?;
        let right = self.replay_candidate(&second, &target)?;
        let mut pair = [(&first, left), (&second, right)];
        if matches!(
            (&pair[0].1, &pair[1].1),
            (Some(AllocationEvaluation::Affordable(x)), Some(AllocationEvaluation::Affordable(y)))
                if y.required_input < x.required_input
        ) {
            pair.swap(0, 1);
        }
        for (proposals, replay) in pair {
            self.check()?;
            self.offer_replay(proposals, true, replay)?;
        }
        completed.insert(plan);
        completed.insert(&reverse);
        Ok(true)
    }

    fn enumerate(
        &mut self,
        plan: &mut Vec<(usize, usize)>,
        start: usize,
        routes_remaining: usize,
        completed: &mut GridReplays,
        pair_orders: bool,
    ) -> Result<()> {
        self.check()?;
        let remaining = self.limits.parts - start;
        let widths = if routes_remaining == 1 {
            vec![remaining]
        } else {
            let balanced = remaining / routes_remaining;
            let mut widths = (1..=remaining - routes_remaining + 1).collect::<Vec<_>>();
            widths.sort_by_key(|width| width.abs_diff(balanced));
            widths
        };
        for width in widths {
            let end = start + width;
            for index in 0..self.paths.len() {
                if self.exhausted {
                    return Ok(());
                }
                if !self.can_split[index]
                    || !self.compatible_prefix(plan, index)
                    || (!plan.is_empty() && self.requires_first_route[index])
                    || plan.iter().any(|&(used, _)| used == index)
                {
                    continue;
                }
                plan.push((index, end));
                if routes_remaining > 1 {
                    self.enumerate(plan, end, routes_remaining - 1, completed, pair_orders)?;
                } else if !(completed.contains(plan)
                    || pair_orders && self.offer_grid_pair(plan, completed)?)
                {
                    let before = self.evaluations;
                    self.evaluate_grid_plan(plan)?;
                    if self.evaluations != before {
                        completed.insert(plan);
                    }
                }
                plan.pop();
            }
        }
        Ok(())
    }

    /// Reserve some work for higher split counts when exhaustive enumeration
    /// cannot fit. Partial scores replay the exact prefix on shared pool state.
    fn seed_large_splits(
        &mut self,
        max_splits: usize,
        completed: &mut GridReplays,
    ) -> Result<()> {
        let ceiling = self.evaluations + (self.limits.max_evaluations - self.evaluations) / 3;
        let mut scored_prefixes = BTreeMap::new();
        for splits in 3..=max_splits {
            let remaining_budget = ceiling.saturating_sub(self.evaluations);
            if remaining_budget == 0 || (remaining_budget < splits && scored_prefixes.is_empty()) {
                break;
            }
            let quota = (remaining_budget / (max_splits - splits + 1))
                .max(splits)
                .min(remaining_budget);
            let end = self.evaluations + quota;
            let mut beam = vec![Vec::new()];
            for depth in 0..splits {
                let boundary = self.limits.parts * (depth + 1) / splits;
                let layer_end =
                    self.evaluations + end.saturating_sub(self.evaluations) / (splits - depth);
                let mut next = Vec::new();
                'prefixes: for prefix in beam {
                    self.check()?;
                    xone_protocol_math::work_budget::check_traversal_budget()?;
                    for index in 0..self.paths.len() {
                        if self.exhausted {
                            break 'prefixes;
                        }
                        if !self.can_split[index]
                            || !self.compatible_prefix(&prefix, index)
                            || (depth != 0 && self.requires_first_route[index])
                            || prefix.iter().any(|&(used, _)| used == index)
                        {
                            continue;
                        }
                        let mut plan = prefix.clone();
                        plan.push((index, boundary));
                        if depth + 1 == splits {
                            if self.evaluations < layer_end && !completed.contains(&plan) {
                                self.evaluate_grid_plan(&plan)?;
                                xone_protocol_math::work_budget::check_traversal_budget()?;
                                completed.insert(&plan);
                            }
                        } else {
                            let score = match scored_prefixes.entry(plan.clone()) {
                                Entry::Occupied(entry) => entry.into_mut(),
                                Entry::Vacant(_) if self.evaluations >= layer_end => continue,
                                Entry::Vacant(entry) => {
                                    let allocation = self.evaluate_grid_plan(&plan)?;
                                    xone_protocol_math::work_budget::check_traversal_budget()?;
                                    entry.insert(allocation.map(|allocation| {
                                        let gross = allocation.gross_output().clone();
                                        (allocation.required_input, gross)
                                    }))
                                }
                            };
                            if let Some((input, gross)) = score {
                                next.push((plan, input.clone(), gross.clone()));
                            }
                        }
                    }
                }
                if next.is_empty() {
                    break;
                }
                next.sort_by(|a, b| {
                    a.1.cmp(&b.1)
                        .then_with(|| b.2.cmp(&a.2))
                        .then_with(|| a.0.cmp(&b.0))
                });
                next.truncate(8);
                beam = next.into_iter().map(|(plan, _, _)| plan).collect();
            }
        }
        Ok(())
    }
}
/// Exhaustiveness covers provided paths, ordered allocation grid, max_splits and
/// each path at most once. Chain costs and the wider market are outside this claim.
pub fn optimize<'a>(
    pools: &'a [Pool],
    paths: &'a (impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &'a Amount,
    max_input: &'a Amount,
    limits: OptimizationLimits,
    funds: Funds<'a>,
    control: Option<(&'a AtomicBool, Instant)>,
) -> Result<ExactOutOptimization> {
    optimize_with_limits(
        pools,
        paths,
        output,
        max_input,
        limits,
        OptimizationExecution {
            budget: control,
            funds: Some(funds),
        },
    )
}

pub fn optimize_with_limits(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'_>,
) -> Result<ExactOutOptimization> {
    optimize_inner(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: None,
        },
        None,
        SplitPricing::InOrder,
    )
}

/// Keep the best complete target allocation when optional refinement runs out.
pub fn optimize_with_refinement_cutoff(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'_>,
    refine_until: Instant,
) -> Result<ExactOutOptimization> {
    optimize_inner(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: Some(refine_until),
        },
        None,
        SplitPricing::InOrder,
    )
}

/// Cost must be in sell-token atoms for the complete candidate. Unknown costs
/// disable adjustment for the entire evaluated set; callback errors abort.
pub fn optimize_with_costs(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    execution: OptimizationExecution<'_>,
    evaluator: &mut dyn FnMut(&ExactOutAllocation) -> Result<Option<Amount>>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_costed(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: execution,
            refinement_until: None,
        },
        CandidateChecks {
            priced_seed: None,
            evaluate: &mut |allocation| evaluator(allocation).map(CandidateCost::from),
            max_plans: None,
        },
        SplitPricing::InOrder,
    )
}

pub fn optimize_with_costs_and_refinement(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    evaluator: &mut dyn FnMut(&ExactOutAllocation) -> Result<Option<Amount>>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_with_candidate_checks(
        pools,
        paths,
        output,
        max_input,
        limits,
        refinement,
        &mut |allocation| evaluator(allocation).map(CandidateCost::from),
    )
}

pub fn optimize_with_candidate_checks(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    evaluator: &mut CostEvaluator<'_, ExactOutAllocation>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_with_budgeted_candidate_checks(
        pools,
        paths,
        output,
        max_input,
        limits,
        refinement,
        CandidateChecks {
            priced_seed: None,
            evaluate: evaluator,
            max_plans: None,
        },
    )
}

pub fn optimize_with_budgeted_candidate_checks(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    checks: CandidateChecks<'_, ExactOutAllocation>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_costed(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        checks,
        SplitPricing::InOrder,
    )
}

/// Opt in only when the evaluator can use a cheaper complete allocation to
/// bound later fees. Every affordable replay still reaches the evaluator.
pub fn optimize_with_input_ordered_candidate_checks(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    checks: CandidateChecks<'_, ExactOutAllocation>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_costed(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        checks,
        SplitPricing::LowerInputFirst,
    )
}

/// Permit over-budget ordered allocations to seed a separately bound shared
/// execution. The ordinary evaluator never sees those allocations.
pub fn optimize_with_shared_candidate_checks(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    checks: CandidateChecks<'_, ExactOutAllocation>,
) -> Result<CostOptimization<ExactOutOptimization>> {
    optimize_costed(
        pools, paths, output, max_input, limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        checks, SplitPricing::SharedOverBudget,
    )
}

/// Rank only complete allocations that pass the caller's plan admission.
pub fn optimize_with_admission(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    refinement: RefinementExecution<'_>,
    admit: &mut AdmissionEvaluator<'_, ExactOutAllocation>,
) -> Result<ExactOutOptimization> {
    let mut scorer = Scorer::admission(admit);
    optimize_inner(
        pools,
        paths,
        output,
        max_input,
        limits,
        AllocationExecution {
            runtime: refinement.execution,
            refinement_until: Some(refinement.refine_until),
        },
        Some(&mut scorer),
        SplitPricing::InOrder,
    )
}

fn optimize_costed(
    pools: &[Pool],
    paths: &(impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &Amount,
    max_input: &Amount,
    limits: OptimizationLimits,
    execution: AllocationExecution<'_>,
    checks: CandidateChecks<'_, ExactOutAllocation>,
    split_pricing: SplitPricing,
) -> Result<CostOptimization<ExactOutOptimization>> {
    let mut scorer = Scorer::new(checks);
    let mut optimized = optimize_inner(
        pools,
        paths,
        output,
        max_input,
        limits,
        execution,
        Some(&mut scorer),
        split_pricing,
    )?;
    let (allocation, ranking) =
        scorer.finish(optimized.allocation, optimized.off_grid_evaluations > 0);
    optimized.selected_outside_grid = optimized.off_grid_evaluations > 0
        && !on_grid(
            output,
            limits.distinct_parts(output),
            allocation
                .routes
                .iter()
                .map(|route| &route.output_target().0),
        );
    optimized.allocation = allocation;
    Ok(CostOptimization {
        optimization: optimized,
        ranking,
    })
}

fn optimize_inner<'a>(
    pools: &'a [Pool],
    paths: &'a (impl xone_routing::CandidatePaths<ExactOutPathQuote> + ?Sized),
    output: &'a Amount,
    max_input: &'a Amount,
    limits: OptimizationLimits,
    execution: AllocationExecution<'a>,
    scorer: Option<&mut Scorer<'_, ExactOutAllocation>>,
    split_pricing: SplitPricing,
) -> Result<ExactOutOptimization> {
    let funds = execution.runtime.funds;
    let deferred = if limits.max_splits >= 2 { paths.deferred() } else { &[] };
    let primary_count = super::primary_path_count(paths);
    let paths = paths.priced();
    if pools
        .first()
        .is_some_and(|p| p.chain_key.starts_with("solana:"))
        && (output.0.bits() > 64 || max_input.0.bits() > 64)
    {
        return Err(err("EXACT_OUT_SOLANA_AMOUNT_WIDTH"));
    }
    if !(1..=100).contains(&limits.parts)
        || !(1..=MAX_SPLITS).contains(&limits.max_splits)
        || limits.max_evaluations == 0
        || limits.max_evaluations > 1_000_000
        || primary_count > 256
        || output.0.is_zero()
        || output.0.bits() > 256
        || max_input.0.bits() > 256
    {
        return Err(err("EXACT_OUT_OPTIMIZATION_BUDGET"));
    }
    if paths.is_empty() {
        return Err(err("NO_ROUTE"));
    }
    execution.check_deadline()?;
    let mut unique = BTreeSet::new();
    if paths
        .iter()
        .any(|path| !unique.insert(path.edges.as_slice()))
    {
        return Err(err("EXACT_OUT_DUPLICATE_CANDIDATE"));
    }
    super::validate_candidate_pair(
        pools,
        paths.iter().map(|path| (path.edges.as_slice(), path.tokens.as_slice())),
    )?;
    let (requires_first_route, family) =
        split_requirements(pools, paths.iter().map(|path| path.edges.as_slice()), funds.is_some());
    let can_split = family.iter().map(Option::is_some).collect();
    let (count, _, splits) = grid_scope(&family, &requires_first_route, output, limits);
    let limits = OptimizationLimits {
        max_splits: splits,
        parts: limits.distinct_parts(output),
        ..limits
    };
    let prepared_bank = pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect::<BTreeMap<_, _>>();
    let (prepared, prepared_error) = match PreparedExactOutSnapshot::from_owned(prepared_bank, funds) {
        Ok(snapshot) => (Some(snapshot), None),
        Err(error) => (None, Some(error)),
    };
    let mut solver = Solver {
        pools,
        paths,
        primary_count,
        requires_first_route,
        can_split,
        family,
        output,
        boundaries: (0..=limits.parts)
            .map(|part| &output.0 * part / limits.parts)
            .collect(),
        max_input,
        funds,
        limits,
        execution,
        prepared: prepared.as_ref(),
        prepared_error,
        evaluations: 0,
        off_grid_evaluations: 0,
        best: None,
        best_splits: SplitLeaders::new(),
        shared_splits: SplitLeaders::new(),
        over_budget_shared_splits: (split_pricing == SplitPricing::SharedOverBudget)
            .then(SplitLeaders::new),
        over_budget_splits: SplitLeaders::new(),
        single_route_baseline: None,
        exhausted: false,
        over_budget: false,
        repricing_limit_hit: false,
        scorer,
    };
    let grid_splits = splits.min(limits.parts);
    let is_fundable_full_probe = |path: &ExactOutPathQuote| {
        path.output_target() == output && &path.amount_in <= max_input
    };
    let fundable_full_probes = paths.iter().filter(|path| is_fundable_full_probe(path)).count();
    let mut retained_seed: Vec<_> = paths
        .iter()
        .enumerate()
        .filter(|(index, _)| solver.can_split[*index])
        .filter_map(|(index, path)| {
            path.split_seed_output
                .as_ref()
                .filter(|amount| !amount.0.is_zero())
                .map(|amount| (index, amount.0.clone()))
        })
        .collect();
    let retained_seed = (retained_seed.len() >= 2
        && retained_seed.len() <= splits
        && retained_seed.iter().map(|(_, amount)| amount).sum::<BigUint>() == output.0
        && solver.order_split(&mut retained_seed))
        .then_some(retained_seed);
    let seed_limit = limits.single_route_seed_limit(
        paths.len(),
        splits,
        fundable_full_probes,
    );
    let seed_limit = solver.scorer.as_ref().map_or(seed_limit, |scorer| {
        scorer.single_route_seed_limit(seed_limit, splits)
    });
    // A retained fill deserves the first replay when none of the whole-order
    // probes fits. The single routes can still compete in the deferred pass.
    let seed_limit = if retained_seed.is_some() && fundable_full_probes == 0 {
        0
    } else {
        seed_limit
    };
    let mut seed_limited = seed_limit < paths.len();
    let mut seeds = paths.iter().collect::<Vec<_>>();
    let is_primary = |path: &&ExactOutPathQuote| {
        paths[..primary_count].iter().any(|candidate| std::ptr::eq(candidate, *path))
    };
    seeds.sort_by(|a, b| {
        is_fundable_full_probe(b)
            .cmp(&is_fundable_full_probe(a))
            .then_with(|| is_primary(b).cmp(&is_primary(a)))
            .then_with(|| compare_input_rates(a, b))
    });
    if let Some(scorer) = &solver.scorer {
        scorer.prioritize_full_seeds(
            &mut seeds[..fundable_full_probes],
            seed_limit.min(limits.max_evaluations),
            |path| path.edges.len() == 1,
            |path, seed| paths.get(seed).is_some_and(|p| std::ptr::eq(p, *path)),
        );
    }
    let mut seeds = seeds.into_iter();
    let seeded = (|| {
        for path in seeds.by_ref().take(seed_limit) {
            solver.evaluate(
                &[ExactOutProposal {
                    edges: path.edges.clone(),
                    amount_out: output.clone(),
                }],
                output,
            )?;
            if solver.exhausted {
                break;
            }
        }
        Ok(())
    })();
    let mut single_route_evaluations = solver.evaluations;
    let mut used_independent_grid = false;
    let mut independent_grid_evaluations = 0;
    let mut grid_exhaustive = false;
    let mut attained_amount_bound = None;
    let mut off_grid = Vec::new().into_iter();
    let mut postponed = Vec::new();
    let mut off_grid_seeds = BTreeSet::new();
    let mut completed = GridReplays::default();
    let mut seed_truncated = false;
    let initial_step = (&output.0 / limits.parts / 2u8).max(BigUint::one());
    let refinement = seeded.and_then(|()| {
        if splits == 1 || solver.exhausted {
            grid_exhaustive = !seed_limited && !solver.exhausted;
            return Ok(());
        }
        let improvement_limit = solver.evaluations
            + (limits.max_evaluations - solver.evaluations).div_ceil(3);
        // Reprice the retained split against the input cap before reserving
        // the remaining work for grid proposals.
        let first_only = solver.requires_first_route.clone();
        let mut capacity = super::search::CapacityReplays::default();
        let mut try_capacity = |solver: &mut Solver<'_, '_, '_>, seed, retained: bool| {
            let improving = !retained && solver.best.is_some();
            let end = if improving { improvement_limit } else { limits.max_evaluations };
            let off_grid_limit = limits.max_evaluations.checked_sub(count);
            let grid_only = (improving && off_grid_limit.is_some_and(|n| solver.off_grid_evaluations >= n))
                .then_some((output, limits.parts));
            capacity.try_seed(seed, &mut off_grid_seeds, &first_only, grid_only, |plan| {
                let before = solver.scorer.as_deref().map_or(0, Scorer::rejection_count);
                let off_grid_before = solver.off_grid_evaluations;
                solver.evaluate_integer_candidates(
                    &mut vec![plan].into_iter(),
                    end,
                    Some(&mut completed),
                )?;
                // A rejected off-grid replay may have used the last spare
                // slot. Its equal-quantity reverse is also off-grid.
                Ok(solver.evaluations < end
                    && (solver.off_grid_evaluations == off_grid_before
                        || off_grid_limit.is_none_or(|n| solver.off_grid_evaluations < n))
                    && solver.scorer.as_deref().is_some_and(|s| s.rejection_count() > before))
            })
        };
        if let Some(seed) = retained_seed {
            try_capacity(&mut solver, seed, true)?;
        }
        if solver.evaluations < limits.max_evaluations
            && (seed_limited || solver.execution.refinement_until.is_some())
            && paths.iter().any(|path| path.output_target() < output)
        {
            // A capacity-limited route may supply the cheapest shard even
            // when another route can fill the entire order. Reserve the rest
            // of the budget for grid and off-grid refinement.
            let families = solver.family.clone();
            let by_id = pools.iter().map(|pool| (pool.pool_id.as_str(), pool)).collect();
            let execution = solver.execution;
            // Capacity probes are part of the request budget. The optional
            // refinement cutoff is handled by the solver and must not turn a
            // cancellation or hard deadline into a refinement result here.
            let check = move || execution.check_deadline();
            for family in split_families(&families) {
                let eligible_probes = || paths.iter().enumerate().filter(|(index, _)| family.accepts(families[*index]));
                let affordable = || eligible_probes()
                    .filter(|(_, path)| &path.amount_in <= max_input);
                let probes = || affordable()
                    // A full-order probe cannot start a split. Leave it available
                    // after smaller probes, when its actual target can be reduced.
                    .filter(|(_, path)| path.output_target() < output)
                    .chain(affordable().filter(|(_, path)| path.output_target() >= output))
                    .map(|(index, path)| (index, path.output_target(), &path.amount_in, path.edges.as_slice()));
                let oversized_probes = eligible_probes()
                    .filter(|(_, path)| &path.amount_in > max_input)
                    .map(|(index, path)| (index, path.output_target(), &path.amount_in, path.edges.as_slice()));
                let mut cheap_probes = probes().collect::<Vec<_>>();
                cheap_probes.sort_by(|(a, target_a, _, _), (b, target_b, _, _)| {
                    (*target_a >= output)
                        .cmp(&(*target_b >= output))
                        .then_with(|| compare_input_rates(&paths[*a], &paths[*b]))
                });
                let mut seeds = capacity_seed_results(&by_id, output, splits, Some(max_input), false, &first_only, probes(), check)
                    .chain(capacity_seed_results(
                        &by_id, output, splits, Some(max_input), false, &first_only, cheap_probes.iter().copied(), check,
                    ))
                    .chain(capacity_seed_results(
                        &by_id, output, splits, Some(max_input), true, &first_only, probes().chain(oversized_probes.clone()), check,
                    ))
                    .chain(capacity_seed_results(
                        &by_id, output, splits, Some(max_input), true, &first_only,
                        cheap_probes.iter().copied().chain(oversized_probes), check,
                    ));
                while solver.evaluations < limits.max_evaluations
                    && (solver.best.is_none() || solver.evaluations < improvement_limit)
                {
                    let Some(seed) = seeds.next() else { break; };
                    let mut seed = match seed {
                        Ok(CapacitySeed::Plan(seed)) => seed,
                        Ok(CapacitySeed::Truncated) => {
                            seed_truncated = true;
                            continue;
                        }
                        Err(error) => return Err(error),
                    };
                    if !solver.order_split(&mut seed) {
                        continue;
                    }
                    try_capacity(&mut solver, seed, false)?;
                }
            }
        }
        if solver.evaluations == limits.max_evaluations {
            // Capacity seeds can consume the budget before the grid starts.
            grid_exhaustive = !seed_limited
                && solver.evaluations - solver.off_grid_evaluations >= count;
            solver.exhausted |= !grid_exhaustive;
            return Ok(());
        }
        let can_prove = deferred.is_empty() && !seed_limited
            && solver.execution.refinement_until.is_some()
            && solver.scorer.as_ref().is_none_or(|scorer| !scorer.ranks_costs())
            && count > limits.max_evaluations;
        if can_prove {
            attained_amount_bound = solver.attained_bound()?;
            if attained_amount_bound.is_some() {
                return Ok(());
            }
        }
        let fee_seed_overhead = solver.seed_fee_topologies(count, grid_splits, &mut completed)?;
        if solver.execution.refinement_until.is_some() {
            let off_grid_limit = if seed_limited || count > limits.max_evaluations {
                // Preserve evaluations for grid candidates when exhaustive
                // search is unaffordable. Unused evaluations can return
                // to the remaining off-grid candidates after the grid pass.
                solver.evaluations + (limits.max_evaluations - solver.evaluations) / 2
            } else {
                // Leave room for every unvisited grid plan when the grid fits.
                let grid_evaluations =
                    solver.evaluations - solver.off_grid_evaluations - fee_seed_overhead;
                limits.max_evaluations - count.saturating_sub(grid_evaluations)
            };
            let mut proposals = solver.off_grid_candidates()?;
            proposals.retain(|proposal| !off_grid_seeds.contains(proposal));
            off_grid_seeds.extend(proposals.iter().cloned());
            off_grid = proposals.into_iter();
            solver.evaluate_off_grid(&mut off_grid, off_grid_limit)?;
            // Strict delivery fixes the gross-output tie. Every single route
            // has already competed, so a winning two-route split also
            // settles the fewest-routes tie among all remaining plans.
            if can_prove
                && solver.best.as_ref().is_some_and(|best| {
                    best.routes.len() == 2
                        && solver.single_route_baseline
                            .as_ref()
                            .is_none_or(|baseline| best.required_input < baseline.required_input)
                })
            {
                attained_amount_bound = solver.attained_bound()?;
                if attained_amount_bound.is_some() {
                    return Ok(());
                }
            }
        }
        let remaining = limits.max_evaluations - solver.evaluations;
        let admission = solver.scorer.as_ref().is_some_and(|scorer| !scorer.ranks_costs());
        let minimum_grid_work = if admission {
            MIN_INDEPENDENT_GRID_EVALUATIONS * GRID_ADMISSION_EVALUATION_DIVISOR
        } else {
            MIN_INDEPENDENT_GRID_EVALUATIONS
        };
        // Pair deployments require cross-route identity checks on ordered replay.
        if grid_splits >= 2 && remaining >= minimum_grid_work
            && solver.family.iter().flatten().all(|family| family.group() == SplitFamily::General)
            // An individually valid LFJ pair may share a conflicting bank,
            // token digest or bin step with another candidate. Evaluate the
            // whole ordered proposal before allowing it to replace a single.
            && !(solver.funds.is_some()
                && pools.first().is_some_and(|p| p.chain_key == "evm:43114")
                && xone_routing::exact_out::uses_avalanche_lfj_paths(
                    paths.iter().map(|path| path.edges.as_slice())
                ))
            && solver.scorer.as_ref().is_none_or(|scorer| !scorer.ranks_costs())
            && limits.parts <= MAX_INDEPENDENT_GRID_PARTS
        {
            let allow_partial = count > limits.max_evaluations
                && remaining / 3 >= MIN_INDEPENDENT_GRID_EVALUATIONS;
            let eligible = paths.iter().enumerate().filter_map(|(index, path)| {
                solver.can_split[index].then_some((index, path.edges.as_slice()))
            });
            if let Some((indices, complete)) = independent_grid_scope(pools, eligible, allow_partial, || solver.check())? {
                let before = solver.evaluations;
                let evaluation_end = independent_grid_evaluation_end(before, remaining, complete, admission);
                let grid = solver.independent_grid(grid_splits, &indices, evaluation_end, &mut completed);
                independent_grid_evaluations = solver.evaluations - before;
                used_independent_grid = grid? && complete;
            }
        }
        if !used_independent_grid && !solver.exhausted {
            if grid_splits >= 2 && count > limits.max_evaluations {
                super::with_split_traversal_budget(2, || {
                    solver.seed_shared_pair_orders(&mut completed, &mut off_grid_seeds)?;
                    solver.seed_large_splits(grid_splits, &mut completed)
                })?;
                let quota = (limits.max_evaluations - solver.evaluations)
                    / EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR;
                if quota > 0 && solver.execution.refinement_until.is_some() {
                    if let Some(center) = solver.local_off_grid_center(&BTreeSet::new())? {
                        let mut neighbors = early_split_neighbors(
                            output,
                            limits.parts,
                            &center,
                            &initial_step,
                            &mut off_grid_seeds,
                        )
                        .into_iter();
                        let end = solver.evaluations + quota;
                        let early = super::with_split_traversal_budget(
                            EARLY_SPLIT_REFINEMENT_EVALUATION_DIVISOR as u64,
                            || solver.evaluate_off_grid(&mut neighbors, end),
                        );
                        postponed.extend(neighbors);
                        early?;
                    }
                }
            }
            // Keep seeded and budget-limited searches in their original order.
            let work = count + solver.off_grid_evaluations + fee_seed_overhead;
            let pair_orders = split_pricing == SplitPricing::LowerInputFirst
                && !seed_limited
                && work <= limits.max_evaluations
                && solver
                    .scorer
                    .as_ref()
                    .and_then(|s| s.max_plans())
                    .is_some_and(|n| n >= work);
            for depth in 2..=grid_splits {
                if solver.exhausted {
                    break;
                }
                solver.enumerate(
                    &mut Vec::new(),
                    0,
                    depth,
                    &mut completed,
                    pair_orders && depth == 2,
                )?;
            }
        }
        let split_grid_exhaustive = !solver.exhausted;
        // The initial pass reserves work for splits. If split enumeration
        // leaves room, let the deferred single routes compete as well.
        for path in seeds {
            if solver.evaluations == limits.max_evaluations {
                break;
            }
            let before = solver.evaluations;
            let result = solver.evaluate(
                &[ExactOutProposal {
                    edges: path.edges.clone(),
                    amount_out: output.clone(),
                }],
                output,
            );
            single_route_evaluations += solver.evaluations - before;
            result?;
        }
        seed_limited = single_route_evaluations < paths.len();
        grid_exhaustive = split_grid_exhaustive && !seed_limited;
        // The grid's probe allowance can end before the request's allowance.
        // Pending splits can still use any remaining evaluations and steps.
        solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
        let mut step = initial_step.clone();
        let mut finished = BTreeSet::new();
        let mut paused = Vec::new();
        let neighbors = |solver: &Solver<'_, '_, '_>, center: &[(usize, BigUint)], step: &BigUint,
                         completed: &GridReplays, seen: &mut BTreeSet<_>| -> Result<_> {
            Ok(if step.is_zero() {
                let grid = SplitGrid {
                    total: output,
                    parts: limits.parts,
                    exhaustive: split_grid_exhaustive,
                    completed,
                    uses_widths: false,
                };
                let qualify = |plan: &mut [(usize, BigUint)]| {
                    solver.check()?;
                    Ok(solver.order_split(plan))
                };
                let uncovered = |plan: &mut [(usize, BigUint)]| {
                    Ok(qualify(plan)? && !grid.covered(plan))
                };
                let mut neighbors = merge_split_route_neighbors(center, seen, uncovered)?;
                neighbors.extend(shared_split_order_neighbors(
                    &grid, center, pools, |index| &paths[index].edges,
                    seen, qualify,
                )?);
                let alternatives = || (0..paths.len()).filter(|&path| solver.can_split[path]);
                neighbors.extend(expand_split_route_neighbors(
                    center, splits, alternatives(), seen, uncovered,
                )?);
                neighbors.extend(split_route_replacements(
                    &grid, center, alternatives(), seen, qualify,
                )?);
                neighbors
            } else {
                integer_split_neighbors(output, limits.parts, center, step, seen)
            }.into_iter())
        };
        let mut evaluation_end = None;
        while solver.execution.refinement_until.is_some()
            && off_grid.len() == 0
            && finished.len() < MAX_SPLIT_REFINEMENT_STARTS
            && (!split_grid_exhaustive || output.0 > BigUint::from(limits.parts))
        {
            let Some(center) = solver.local_off_grid_center(&finished)? else {
                break;
            };
            let end = match evaluation_end {
                Some(end) => end,
                None => {
                    let mut alternatives = finished.clone();
                    alternatives.insert(split_topology(&center));
                    let end = split_refinement_evaluation_end(
                        solver.evaluations,
                        limits.max_evaluations,
                        solver.local_off_grid_center(&alternatives)?.is_some(),
                    );
                    evaluation_end = Some(end);
                    end
                }
            };
            let replacing = step.is_zero();
            off_grid = neighbors(&solver, &center, &step, &completed, &mut off_grid_seeds)?;
            if off_grid.len() == 0 {
                if replacing {
                    finished.insert(split_topology(&center));
                    step.clone_from(&initial_step);
                    evaluation_end = None;
                } else {
                    step >>= 1;
                }
                continue;
            }
            if solver.evaluations == limits.max_evaluations {
                break;
            }
            solver.evaluate_integer_candidates(
                &mut off_grid,
                end,
                replacing.then_some(&mut completed),
            )?;
            if solver.evaluations == end && end < limits.max_evaluations {
                // This is a handoff to another topology. Postponed neighbors
                // can still be evaluated within the request's remaining budget.
                postponed.extend(off_grid.by_ref());
                if grid_exhaustive {
                    if let Some(next) = solver.local_off_grid_center(&finished)? {
                        if split_topology(&next) == split_topology(&center) && (!replacing || next != center) {
                            paused.push((next, if replacing { initial_step.clone() } else { step.clone() }));
                        }
                    }
                }
                finished.insert(split_topology(&center));
                step.clone_from(&initial_step);
                evaluation_end = None;
                continue;
            }
            if replacing && off_grid.len() == 0 {
                if solver.local_off_grid_center(&finished)?.is_none_or(|next| next == center) {
                    finished.insert(split_topology(&center));
                    evaluation_end = None;
                }
                step.clone_from(&initial_step);
            }
        }
        if off_grid.len() == 0 && !postponed.is_empty() {
            off_grid = std::mem::take(&mut postponed).into_iter();
            solver.evaluate_integer_candidates(&mut off_grid, limits.max_evaluations, Some(&mut completed))?;
        }
        if grid_exhaustive && off_grid.len() == 0 && solver.execution.refinement_until.is_some() {
            let remaining = limits.max_evaluations - solver.evaluations;
            let mut pending = Vec::new();
            let mut deferred = Vec::new();
            for family in split_families(&solver.family) {
                let (proposals, triple) = super::search::remaining_shared_splits(
                    pools, paths.iter().enumerate().filter_map(|(i, path)| {
                        family.accepts(solver.family[i]).then_some((i, path.edges.as_slice()))
                    }),
                    output, OptimizationLimits { max_evaluations: remaining - pending.len(), ..limits },
                    Quantity::Output, &solver.requires_first_route, &off_grid_seeds, || solver.check(),
                )?;
                off_grid_seeds.extend(proposals.iter().cloned());
                pending.extend(proposals);
                deferred.extend(triple);
                // Keep the extra candidate as a truncation witness across families.
                if pending.len() > remaining {
                    break;
                }
            }
            off_grid = pending.into_iter();
            solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
            // Drain every family's integer plans before spending time on
            // estimates. Score each batch before scanning the next family.
            for triple in deferred {
                triple.queue(&mut off_grid, limits.max_evaluations - solver.evaluations,
                    &mut off_grid_seeds, || solver.check())?;
                solver.evaluate_off_grid(&mut off_grid, limits.max_evaluations)?;
            }
        }
        // The next finer step or order change need not have been queued at
        // handoff. Check for an actual missed neighbor after all backfills.
        for (center, mut step) in paused {
            while off_grid.len() == 0 {
                solver.check()?;
                off_grid = neighbors(&solver, &center, &step, &completed, &mut off_grid_seeds)?;
                if step.is_zero() {
                    break;
                }
                step >>= 1;
            }
        }
        Ok(())
    });
    let refinement = refinement.and_then(|()| {
        for (index, edges) in deferred {
            for part in 1..limits.parts {
                let a = &solver.boundaries[part];
                let pair = [
                    ExactOutProposal { edges: paths[*index].edges.clone(), amount_out: Amount(a.clone()) },
                    ExactOutProposal { edges: edges.clone(), amount_out: Amount(&output.0 - a) },
                ];
                // There is no ordinary route index for an over-budget refinement.
                match solver.replay_candidate(&pair, output)? {
                    Some(AllocationEvaluation::Affordable(candidate)) => solver.offer_affordable(candidate)?,
                    Some(AllocationEvaluation::OverBudget(_)) => solver.over_budget = true,
                    None if solver.exhausted => { grid_exhaustive = false; return Ok(()); }
                    None => {}
                }
            }
        }
        Ok(())
    });
    // Pending proposals witness an allocation limit only on a normal return.
    // A deadline, traversal cutoff or failed price check can also leave them queued.
    let allocation_limit_hit = solver.exhausted
        || seed_truncated
        || solver.repricing_limit_hit
        || (refinement.is_ok()
            && (seed_limited
                || ((off_grid.len() != 0 || !postponed.is_empty()) && attained_amount_bound.is_none())));
    let (refinement_deadline_hit, work_exhausted) = solver
        .execution
        .finish_allocation(refinement, solver.has_proposal())?;
    let candidate_checks_interrupted = solver.scorer.as_ref().is_some_and(|s| s.had_interruption());
    // An interrupted check leaves that candidate's eligibility unknown,
    // even if the enumeration reached every grid point.
    grid_exhaustive &= !candidate_checks_interrupted && !solver.repricing_limit_hit;
    solver.exhausted = allocation_limit_hit
        || refinement_deadline_hit
        || work_exhausted
        || candidate_checks_interrupted;
    let ordered_execution_available = solver.best.is_some();
    let mut shared_split_candidates = solver.shared_splits.into_entries();
    if let Some(leaders) = solver.over_budget_shared_splits {
        shared_split_candidates.extend(leaders.into_entries());
    }
    let allocation = solver.best.or_else(|| shared_split_candidates.first().cloned()).ok_or_else(|| {
        err(if solver.exhausted {
            "BUDGET_EXHAUSTED"
        } else if solver.scorer.as_ref().is_some_and(|s| s.execution_unverified()) {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        } else if solver
            .scorer
            .as_ref()
            .is_some_and(|s| s.ranks_costs() && s.execution_rejected())
        {
            "SIMULATION_FAILED"
        } else if solver.scorer.as_ref().is_some_and(|s| s.execution_rejected()) {
            "NO_EXECUTABLE_ALLOCATION"
        } else if solver.over_budget {
            "EXACT_OUT_MAX_INPUT"
        } else {
            "NO_ROUTE"
        })
    })?;
    let off_grid_pending = if attained_amount_bound.is_none() {
        off_grid
            .as_slice()
            .iter()
            .chain(&postponed)
            .filter(|plan| !on_grid(output, limits.parts, plan.iter().map(|(_, amount)| amount)))
            .count()
    } else {
        0
    };
    let selected_outside_grid = solver.off_grid_evaluations > 0
        && !on_grid(
            output,
            limits.parts,
            allocation
                .routes
                .iter()
                .map(|route| &route.output_target().0),
        );
    Ok(ExactOutOptimization {
        allocation,
        ordered_execution_available,
        shared_split_candidates,
        single_route_baseline: solver.single_route_baseline,
        single_route_evaluations,
        evaluations: solver.evaluations,
        budget_exhausted: solver.exhausted,
        allocation_limit_hit,
        refinement_deadline_hit,
        grid_exhaustive: grid_exhaustive
            && !work_exhausted
            && !solver.scorer.as_ref().is_some_and(|s| s.had_interruption()),
        used_independent_grid,
        independent_grid_evaluations,
        attained_amount_bound,
        off_grid_evaluations: solver.off_grid_evaluations,
        off_grid_pending,
        selected_outside_grid,
    })
}

#[cfg(test)]
mod prepared_exact_out_tests {
    use super::*;
    use std::collections::BTreeMap;

    #[test]
    fn prepared_error_consumes_an_evaluation_before_returning() {
        let pools = Vec::new();
        let paths = Vec::new();
        let output: Amount = "1".parse().unwrap();
        let max_input: Amount = "1".parse().unwrap();
        let execution = AllocationExecution {
            runtime: OptimizationExecution {
                budget: None,
                funds: None,
            },
            refinement_until: None,
        };
        let limits = OptimizationLimits {
            parts: 1,
            max_splits: 1,
            max_evaluations: 1,
        };
        let mut solver = Solver {
            pools: &pools,
            paths: &paths,
            primary_count: 0,
            requires_first_route: Vec::new(),
            can_split: Vec::new(),
            family: Vec::new(),
            output: &output,
            boundaries: Vec::new(),
            max_input: &max_input,
            funds: None,
            limits,
            execution,
            prepared: None,
            prepared_error: Some(err("PREPARED_ERROR")),
            evaluations: 0,
            off_grid_evaluations: 0,
            best: None,
            best_splits: SplitLeaders::new(),
            shared_splits: SplitLeaders::new(),
            over_budget_shared_splits: Some(SplitLeaders::new()),
            over_budget_splits: SplitLeaders::new(),
            single_route_baseline: None,
            exhausted: false,
            over_budget: false,
            repricing_limit_hit: false,
            scorer: None,
        };
        assert!(solver.replay_candidate(&[], &output).unwrap().is_none());
        assert_eq!(solver.evaluations, 1);
        assert!(!solver.exhausted);
    }

    #[test]
    fn prepared_exact_out_allocation_matches_public_candidate() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let pool: Pool = serde_json::from_value(data["cases"][0]["pools"][0].clone()).unwrap();
        let edge = Edge {
            orca_two_hop: false,
            pool_id: pool.pool_id.clone(),
            protocol: pool.protocol.clone(),
            zero_for_one: true,
            to: pool.token1.clone(),
            from_token: None,
        };
        let output: Amount = "1".parse().unwrap();
        let max_input: Amount = "1000000000000000000000000".parse().unwrap();
        let proposal = ExactOutProposal { edges: vec![edge], amount_out: output.clone() };
        let funds = Funds {
            sender: data["context"]["sender"].as_str().unwrap(),
            recipient: data["context"]["recipient"].as_str().unwrap(),
        };
        let public = evaluate_allocation(
            std::slice::from_ref(&pool),
            std::slice::from_ref(&proposal),
            &output,
            &max_input,
            funds,
        )
        .unwrap();
        let bank = BTreeMap::from([(pool.pool_id.clone(), pool.clone())]);
        let prepared = PreparedExactOutSnapshot::new(&bank, Some(funds)).unwrap();
        let prepared_result = evaluate_allocation_candidate_prepared(
            std::slice::from_ref(&pool),
            std::slice::from_ref(&proposal),
            &output,
            &max_input,
            Some(funds),
            Some(&prepared),
        )
        .unwrap();
        let AllocationEvaluation::Affordable(prepared) = prepared_result else {
            panic!("prepared candidate unexpectedly exceeded its input budget");
        };
        assert_eq!(prepared, public);
        assert_eq!(prepared.routes, public.routes);
    }

    #[test]
    fn prepared_exact_out_multi_route_matches_public_candidate_in_reverse_order() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let case = &data["cases"][0];
        let mut pools: Vec<Pool> = serde_json::from_value(case["pools"].clone()).unwrap();
        pools[3] = pools[0].clone();
        pools[3].pool_id = "0x9999999999999999999999999999999999999999".into();
        let make_proposal = |pool: &Pool| ExactOutProposal {
            edges: vec![Edge {
                orca_two_hop: false,
                pool_id: pool.pool_id.clone(),
                protocol: pool.protocol.clone(),
                zero_for_one: true,
                to: pool.token1.clone(),
                from_token: None,
            }],
            amount_out: "1".parse().unwrap(),
        };
        let proposals = vec![make_proposal(&pools[3]), make_proposal(&pools[0])];
        let output: Amount = "2".parse().unwrap();
        let max_input: Amount = "1000000000000000000000000".parse().unwrap();
        let funds = Funds {
            sender: "0x1111111111111111111111111111111111111111",
            recipient: "0x2222222222222222222222222222222222222222",
        };
        let public = evaluate_allocation(&pools, &proposals, &output, &max_input, funds).unwrap();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let prepared = PreparedExactOutSnapshot::new(&bank, Some(funds)).unwrap();
        let prepared_result = evaluate_allocation_candidate_prepared(
            &pools,
            &proposals,
            &output,
            &max_input,
            Some(funds),
            Some(&prepared),
        )
        .unwrap();
        let AllocationEvaluation::Affordable(prepared) = prepared_result else {
            panic!("prepared exact-out candidate unexpectedly exceeded its input budget");
        };
        assert_eq!(prepared, public);
        assert_eq!(prepared.routes, public.routes);
    }

    #[test]
    fn prepared_exact_out_no_funds_matches_public_single_and_multi_route_candidates() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let case = &data["cases"][0];
        let mut pools: Vec<Pool> = serde_json::from_value(case["pools"].clone()).unwrap();
        pools[1] = pools[0].clone();
        pools[1].pool_id = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into();
        let make_proposal = |pool: &Pool| ExactOutProposal {
            edges: vec![Edge {
                orca_two_hop: false,
                pool_id: pool.pool_id.clone(),
                protocol: pool.protocol.clone(),
                zero_for_one: true,
                to: pool.token1.clone(),
                from_token: None,
            }],
            amount_out: "1".parse().unwrap(),
        };
        let proposals = vec![make_proposal(&pools[0]), make_proposal(&pools[1])];
        let output: Amount = "2".parse().unwrap();
        let max_input: Amount = "1000000000000000000000000".parse().unwrap();
        let public = evaluate_allocation_candidate_prepared(
            &pools,
            &proposals,
            &output,
            &max_input,
            None,
            None,
        )
        .unwrap();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let prepared = PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let prepared_result = evaluate_allocation_candidate_prepared(
            &pools,
            &proposals,
            &output,
            &max_input,
            None,
            Some(&prepared),
        )
        .unwrap();
        match (prepared_result, public) {
            (
                AllocationEvaluation::Affordable(prepared),
                AllocationEvaluation::Affordable(public),
            ) => assert_eq!(prepared, public),
            (
                AllocationEvaluation::OverBudget(prepared),
                AllocationEvaluation::OverBudget(public),
            ) => assert_eq!(prepared, public),
            _ => panic!("prepared exact-out candidate changed its budget class"),
        }
    }

    #[test]
    fn prepared_exact_out_allocation_failure_matches_public_error() {
        let data: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let pool: Pool = serde_json::from_value(data["cases"][0]["pools"][0].clone()).unwrap();
        let edge = Edge {
            orca_two_hop: false,
            pool_id: pool.pool_id.clone(),
            protocol: pool.protocol.clone(),
            zero_for_one: true,
            to: pool.token1.clone(),
            from_token: None,
        };
        let proposal = ExactOutProposal {
            edges: vec![edge],
            amount_out: Amount::zero(),
        };
        let output: Amount = "1".parse().unwrap();
        let max_input: Amount = "1000000000000000000000000".parse().unwrap();
        let public_error = evaluate_allocation_candidate_prepared(
            std::slice::from_ref(&pool),
            std::slice::from_ref(&proposal),
            &output,
            &max_input,
            None,
            None,
        )
        .unwrap_err();
        let bank = BTreeMap::from([(pool.pool_id.clone(), pool.clone())]);
        let prepared = PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let prepared_error = evaluate_allocation_candidate_prepared(
            std::slice::from_ref(&pool),
            std::slice::from_ref(&proposal),
            &output,
            &max_input,
            None,
            Some(&prepared),
        )
        .unwrap_err();
        assert_eq!(prepared_error, public_error);
    }
}
