mod bpt_wallets;
pub mod path_time;
mod diversity;
mod deferred;
pub use deferred::{CandidatePaths, Candidates};
pub use diversity::MIN_INTERMEDIATE_DEGREE;
mod gas_ranking;
pub use gas_ranking::MAX_FEE_PROBE_PATHS;
#[cfg(test)]
mod graph_storage;
mod storage;
pub use storage::GraphStorage;
pub mod exact_out;
mod replay_scope;
pub use replay_scope::ReplayScope;
mod shared_vault;
mod split_capacity;
mod supplement;
pub use supplement::{
    SupplementStats, MAX_SUPPLEMENT_BFS_EDGES, MAX_SUPPLEMENT_CANDIDATES, MAX_SUPPLEMENT_LABELS,
    MAX_SUPPLEMENT_PRICES, MAX_SUPPLEMENT_VERIFICATIONS, SUPPLEMENT_TIME_DIVISOR,
    SUPPLEMENT_REQUEST_TIME_DIVISOR,
};
pub use split_capacity::{
    bounded_split_capacity, SplitCapacityProbe, SplitCapacityTermination, MAX_SPLIT_CAPACITY_CHECKS,
    MAX_SPLIT_CAPACITY_ROUTES, MAX_SPLIT_PATHS,
};
use imbl::OrdMap;
use indexmap::IndexSet;
use num_traits::Zero;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::Instant,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_protocol_math::quote_exact_in;
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Edge {
    /// The original Whirlpool instruction settles this edge and the next
    /// in one vault-to-vault transaction step.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub orca_two_hop: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_token: Option<String>,
    #[serde(default)]
    pub protocol: String,
    pub pool_id: String,
    pub zero_for_one: bool,
    pub to: String,
}

pub const MAX_SINGLETON_EXECUTION_AMOUNT: u128 = i128::MAX as u128;
pub const SINGLETON_EXECUTION_AMOUNT_RANGE: &str = "V4_SINGLE_AMOUNT_RANGE";

pub fn uses_singleton_signed_execution(edges: &[Edge]) -> bool {
    matches!(
        edges,
        [edge] if matches!(edge.protocol.as_str(),
            "uniswap-v4-advanced" | "pancake-infinity-cl-advanced" | xone_domain::infinity_bin::PROFILE)
    )
}

pub fn validate_singleton_execution_amount(amount: &Amount) -> Result<()> {
    if !(1..u64::from(i128::BITS)).contains(&amount.0.bits()) {
        return Err(err(SINGLETON_EXECUTION_AMOUNT_RANGE));
    }
    Ok(())
}

fn can_pair_orca(first: &Edge, second: &Edge) -> bool {
    !second.orca_two_hop
        && first.from_token.is_none()
        && second.from_token.is_none()
        && xone_domain::orca::supports_swap_profile(&first.protocol)
        && xone_domain::orca::supports_swap_profile(&second.protocol)
}

fn can_quote_orca_pair(pools: &BTreeMap<String, Pool>, first: &Edge, second: &Edge) -> bool {
    can_pair_orca(first, second)
        && pools.get(&first.pool_id).zip(pools.get(&second.pool_id)).is_some_and(|(one, two)| {
            xone_protocol_math::orca_two_hop::validate_pair(
                (one, first.zero_for_one),
                (two, second.zero_for_one),
            )
            .is_ok()
        })
}

fn orca_uses_token_2022(pool: &Pool, token0: bool) -> bool {
    pool.orca_whirlpool
        .as_ref()
        .and_then(|state| state.token_2022.as_ref())
        .is_some_and(|tokens| {
            if token0 {
                tokens.token0.is_some()
            } else {
                tokens.token1.is_some()
            }
        })
}

pub fn validate_orca_two_hop_edges(edges: &[Edge]) -> Result<()> {
    let mut after_pair = false;
    for (index, edge) in edges.iter().enumerate() {
        if edge.orca_two_hop {
            if after_pair
                || !edges
                    .get(index + 1)
                    .is_some_and(|next| can_pair_orca(edge, next))
            {
                return Err(err("ORCA_TWO_HOP_PATH"));
            }
        }
        after_pair = edge.orca_two_hop;
    }
    Ok(())
}
/// Published graphs share ordered tree nodes as well as immutable buckets.
/// Sparse edits copy only the paths to affected keys in each index.
#[derive(Clone, Debug, Default)]
pub struct Graph {
    pub adjacency: OrdMap<String, Arc<Vec<Edge>>>,
    // Distinct active outgoing assets, maintained only for affected buckets.
    intermediate_degrees: OrdMap<String, usize>,
    incoming: OrdMap<String, Arc<Vec<(String, Edge)>>>,
    pub chain_key: String,
    /// Canonical pools retained in the source view but unavailable to this engine.
    pub excluded_pools: BTreeMap<String, String>,
    topologies: OrdMap<String, Arc<PoolTopology>>,
    pool_sources: OrdMap<String, Arc<BTreeSet<String>>>,
    pool_order: Arc<IndexSet<String>>,
    validated: Arc<std::sync::RwLock<ValidatedPools>>,
}

// Standalone callers pass a slice, so keep the handles alive to make all
// later mutations copy-on-write. A replica owns the checked bank itself:
// a weak vector reference cannot pin any expired pool payloads.
#[derive(Debug)]
enum ValidatedPools {
    Standalone(Arc<Vec<Pool>>),
    Published(std::sync::Weak<Vec<Pool>>),
}

impl Default for ValidatedPools {
    fn default() -> Self {
        Self::Published(std::sync::Weak::new())
    }
}

impl ValidatedPools {
    fn pinned(&self) -> Option<Arc<Vec<Pool>>> {
        match self {
            Self::Standalone(rows) => Some(rows.clone()),
            Self::Published(rows) => rows.upgrade(),
        }
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct PoolTopology {
    protocol: String,
    token_behavior: String,
    tokens: Vec<String>,
    multi_asset: bool,
    curve_meta_underlying: bool,
    directions: [bool; 2],
}
impl PoolTopology {
    fn matches(&self, pool: &Pool, directions: [bool; 2]) -> bool {
        self.protocol == pool.protocol
            && self.token_behavior == pool.token_behavior
            && self.directions == directions
            && self.curve_meta_underlying == pool.has_curve_meta_underlying()
            && self.multi_asset == pool.multi_asset.is_some()
            && match &pool.multi_asset {
                Some(state) => self.tokens.iter().eq(state.assets.iter().map(|a| &a.token)),
                None => self.tokens.iter().eq([&pool.token0, &pool.token1]),
            }
    }

    fn of(pool: &Pool, directions: [bool; 2]) -> Self {
        Self {
            protocol: pool.protocol.clone(),
            token_behavior: pool.token_behavior.clone(),
            tokens: pool.multi_asset.as_ref().map_or_else(
                || vec![pool.token0.clone(), pool.token1.clone()],
                |state| {
                    state
                        .assets
                        .iter()
                        .map(|asset| asset.token.clone())
                        .collect()
                },
            ),
            multi_asset: pool.multi_asset.is_some(),
            curve_meta_underlying: pool.has_curve_meta_underlying(),
            directions,
        }
    }
    fn edges(&self, pool_id: &str) -> Vec<(String, Edge)> {
        if !(xone_domain::protocols::protocol(&self.protocol).is_some()
            || self.protocol == "fixture-cpmm")
            || self.token_behavior != "standard"
        {
            return Vec::new();
        }
        let mut edges = Vec::new();
        let mut push = |from: &str, to: &str, zero_for_one: bool| {
            edges.push((
                from.to_owned(),
                Edge {
                    orca_two_hop: false,
                    from_token: self.multi_asset.then(|| from.to_owned()),
                    protocol: self.protocol.clone(),
                    pool_id: pool_id.to_owned(),
                    zero_for_one,
                    to: to.to_owned(),
                },
            ));
        };
        if self.multi_asset {
            if self.protocol == xone_domain::managed_v2_bpt_state::PROTOCOL
                || self.protocol == xone_domain::managed_v2_circuit_state::PROTOCOL
            {
                for token in &self.tokens {
                    push(token, pool_id, false);
                    push(pool_id, token, false);
                }
            }
            for (i, from) in self.tokens.iter().enumerate() {
                for (j, to) in self.tokens.iter().enumerate() {
                    if i != j
                        && !(self.protocol == "balancer-v2-composable-regular"
                            && (from == pool_id || to == pool_id))
                    {
                        push(from, to, i == 0 && j == 1);
                    }
                }
            }
            if self.curve_meta_underlying {
                let coins = xone_domain::curve_meta_state::BASE_COINS;
                let meta = self.tokens[0].as_str();
                for from in coins {
                    push(meta, from, false);
                    push(from, meta, false);
                    for to in coins.into_iter().filter(|&to| from != to) {
                        push(from, to, false);
                    }
                }
            }
        } else {
            if self.directions[0] {
                push(&self.tokens[0], &self.tokens[1], true);
            }
            if self.directions[1] {
                push(&self.tokens[1], &self.tokens[0], false);
            }
        }
        edges
    }
}
impl Graph {
    pub fn build(pools: &[Pool]) -> Result<Self> {
        Ok(Self::default().update(pools)?.unwrap_or_default())
    }

    /// Position in the snapshot used to build or update this graph, including
    /// pools with no searchable edges. The order is shared on state-only updates.
    pub fn pool_position(&self, pool_id: &str) -> Option<usize> {
        self.pool_order.get_index_of(pool_id)
    }

    /// Whether at least one searchable edge belongs to this pool.
    pub fn has_pool_edges(&self, pool_id: &str) -> bool {
        self.pool_sources.contains_key(pool_id)
    }

    /// Count physical pools, not directions, pairs, or excluded source rows.
    pub fn active_pool_count(&self) -> usize {
        self.pool_sources.len()
    }

    /// Direct edges from one token to another in the graph's pool order.
    pub fn edges_between(&self, from: &str, to: &str) -> impl Iterator<Item = &Edge> {
        self.edges_between_entries(from, to)
            .iter()
            .map(|(_, edge)| edge)
    }

    fn edges_between_entries(&self, from: &str, to: &str) -> &[(String, Edge)] {
        let incoming = self
            .incoming
            .get(to)
            .map_or(&[][..], |edges| edges.as_slice());
        let start = incoming.partition_point(|(source, _)| source.as_str() < from);
        let end = incoming.partition_point(|(source, _)| source.as_str() <= from);
        &incoming[start..end]
    }

    /// Incoming edges ordered by source token, then pool order.
    pub fn incoming_edges(&self, to: &str) -> impl ExactSizeIterator<Item = (&str, &Edge)> {
        self.incoming
            .get(to)
            .map_or(&[][..], |edges| edges.as_slice())
            .iter()
            .map(|(source, edge)| (source.as_str(), edge))
    }
    /// Validate a complete bank, then copy only adjacency buckets touched by
    /// changed physical pools. None means the existing graph can be reused.
    /// Admission is recomputed for the complete bank because a dependency or a
    /// shared Vault registration may change availability of otherwise unchanged pools.
    pub fn update(&self, pools: &[Pool]) -> Result<Option<Self>> {
        xone_domain::validate_pool_dependencies(pools.iter())?;
        self.update_rows(pools, None)
    }

    /// The receipt owns exactly the rows that passed scope validation,
    /// including the complete cross-pool dependency check for this block.
    pub fn update_validated(&self, scope: &xone_domain::ValidatedScope) -> Result<Option<Self>> {
        self.update_rows(scope.pools(), Some(scope))
    }

    fn update_rows(
        &self,
        pools: &[Pool],
        scope: Option<&xone_domain::ValidatedScope>,
    ) -> Result<Option<Self>> {
        let mut excluded_pools = xone_domain::unavailable_pool_reasons(pools.iter())?;
        // The existing order is already unique. For a stable scope, checking
        // the borrowed IDs avoids rebuilding both the order and the ID set.
        let same_order = self.pool_order.iter().eq(pools.iter().map(|p| &p.pool_id));
        let mut order = (!same_order).then(|| IndexSet::with_capacity(pools.len()));
        let mut changed = BTreeSet::new();
        let mut topologies = self.topologies.clone();
        let mut chain_key = String::new();
        let prior = self.validated.read().ok().and_then(|v| v.pinned());
        let mut same_storage = same_order;
        for (index, pool) in pools.iter().enumerate() {
            let unchanged = prior.as_ref().is_some_and(|rows| {
                let position = if same_order { Some(index) } else { self.pool_position(&pool.pool_id) };
                position.and_then(|i| rows.get(i)).is_some_and(|old| old.shares_storage(pool))
            });
            same_storage &= unchanged;
            if !unchanged && scope.is_none() {
                pool.validate()?;
            }
            let directions = pool
                .lfj
                .as_ref()
                .map_or([true; 2], xone_domain::lfj::LfjState::liquidity_directions);
            if xone_domain::protocols::protocol(&pool.protocol).is_some_and(|p| p.family == "v2")
                && (pool.reserve0 == Amount::zero() || pool.reserve1 == Amount::zero())
            {
                excluded_pools
                    .entry(pool.pool_id.clone())
                    .or_insert_with(|| "V2_NO_LIQUIDITY".into());
            } else if directions == [false; 2] {
                excluded_pools
                    .entry(pool.pool_id.clone())
                    .or_insert_with(|| "LFJ_NO_REACHABLE_LIQUIDITY".into());
            }
            if let Some(ids) = &mut order {
                if !ids.insert(pool.pool_id.clone()) {
                    return Err(err("DUPLICATE_PHYSICAL_POOL"));
                }
            }
            if !unchanged && !self
                .topologies
                .get(&pool.pool_id)
                .is_some_and(|t| t.matches(pool, directions))
            {
                topologies.insert(
                    pool.pool_id.clone(),
                    Arc::new(PoolTopology::of(pool, directions)),
                );
                changed.insert(&pool.pool_id);
            } else if self.excluded_pools.get(&pool.pool_id) != excluded_pools.get(&pool.pool_id) {
                changed.insert(&pool.pool_id);
            }
            if chain_key.is_empty() {
                chain_key = pool.chain_key.clone();
            }
            if chain_key != pool.chain_key {
                return Err(err("CROSS_CHAIN_GRAPH"));
            }
        }
        if !self.chain_key.is_empty() && !chain_key.is_empty() && self.chain_key != chain_key {
            return Err(err("CROSS_CHAIN_GRAPH"));
        }
        let validated = || match scope {
            Some(scope) => ValidatedPools::Published(Arc::downgrade(scope.pools())),
            None => ValidatedPools::Standalone(Arc::new(pools.to_vec())),
        };
        if changed.is_empty()
            && same_order
            && self.excluded_pools == excluded_pools
            && self.chain_key == chain_key
        {
            // A state-only update returns None and keeps this same graph.
            // Refresh the optimization hint only after all checks succeed.
            // A direct probe of a published graph cannot pin a private bank.
            if !same_storage || scope.is_some() {
                if let Ok(mut cached) = self.validated.write() {
                    if scope.is_some() || matches!(*cached, ValidatedPools::Standalone(_)) {
                        *cached = validated();
                    }
                }
            }
            return Ok(None);
        }
        let pool_order = order.map_or_else(|| self.pool_order.clone(), Arc::new);
        if topologies.len() > pools.len() {
            for id in self.pool_order.difference(&pool_order) {
                topologies.remove(id);
                changed.insert(id);
            }
        }
        let mut next = Self {
            validated: Arc::new(std::sync::RwLock::new(validated())),
            adjacency: self.adjacency.clone(),
            intermediate_degrees: self.intermediate_degrees.clone(),
            incoming: self.incoming.clone(),
            pool_sources: self.pool_sources.clone(),
            ..Self::default()
        };
        let mut affected = BTreeSet::new();
        let mut additions: BTreeMap<String, Vec<Edge>> = BTreeMap::new();
        for id in &changed {
            if let Some(sources) = next.pool_sources.remove(*id) {
                affected.extend(sources.iter().cloned());
            }
            if let Some(topology) = topologies
                .get(*id)
                .filter(|_| !excluded_pools.contains_key(*id))
            {
                let mut sources = BTreeSet::new();
                for (from, edge) in topology.edges(id) {
                    affected.insert(from.clone());
                    sources.insert(from.clone());
                    additions.entry(from).or_default().push(edge);
                }
                if !sources.is_empty() {
                    next.pool_sources.insert((*id).clone(), Arc::new(sources));
                }
            }
        }
        // Preserve the exact order of a full build, including under request
        // budgets: pool order first, each pool's original asset order second.
        if !same_order {
            // Compare ranks among surviving IDs only. Insertions and removals
            // already touched their own buckets and need not shift every rank.
            let old = self.pool_order.intersection(&pool_order);
            let new = pool_order.intersection(&self.pool_order);
            for (before, after) in old.zip(new) {
                if before != after {
                    if let Some(sources) = self.pool_sources.get(before) {
                        affected.extend(sources.iter().cloned());
                    }
                }
            }
        }
        let rank = |edge: &Edge| {
            pool_order
                .get_index_of(&edge.pool_id)
                .expect("every retained edge belongs to a current pool")
        };
        let mut changed_sources = BTreeSet::new();
        for from in affected {
            let mut edges: Vec<Edge> = self
                .adjacency
                .get(&from)
                .into_iter()
                .flat_map(|edges| edges.iter())
                .filter(|edge| !changed.contains(&edge.pool_id))
                .cloned()
                .collect();
            edges.extend(additions.remove(&from).unwrap_or_default());
            edges.sort_by_key(rank);
            if edges.is_empty() {
                next.intermediate_degrees.remove(&from);
                if next.adjacency.remove(&from).is_some() {
                    changed_sources.insert(from);
                }
            } else if self
                .adjacency
                .get(&from)
                .is_none_or(|old| old.as_ref() != &edges)
            {
                let degree = edges.iter().map(|edge| &edge.to).collect::<BTreeSet<_>>().len();
                if degree >= MIN_INTERMEDIATE_DEGREE {
                    next.intermediate_degrees.insert(from.clone(), degree);
                } else {
                    next.intermediate_degrees.remove(&from);
                }
                next.adjacency.insert(from.clone(), Arc::new(edges));
                changed_sources.insert(from);
            }
        }
        let mut incoming_changes = BTreeMap::<String, Vec<(String, Edge)>>::new();
        for source in &changed_sources {
            if let Some(edges) = self.adjacency.get(source) {
                for edge in edges.iter() {
                    incoming_changes.entry(edge.to.clone()).or_default();
                }
            }
            if let Some(edges) = next.adjacency.get(source) {
                for edge in edges.iter() {
                    incoming_changes
                        .entry(edge.to.clone())
                        .or_default()
                        .push((source.clone(), edge.clone()));
                }
            }
        }
        for (target, mut edges) in incoming_changes {
            if let Some(previous) = self.incoming.get(&target) {
                edges.extend(
                    previous
                        .iter()
                        .filter(|(source, _)| !changed_sources.contains(source))
                        .cloned(),
                );
            }
            if edges.is_empty() {
                next.incoming.remove(&target);
            } else {
                // Match a full transpose: source token order, then pool order.
                edges.sort_by(|(a, a_edge), (b, b_edge)| {
                    a.cmp(b).then_with(|| rank(a_edge).cmp(&rank(b_edge)))
                });
                if self
                    .incoming
                    .get(&target)
                    .is_none_or(|old| old.as_ref() != &edges)
                {
                    next.incoming.insert(target, Arc::new(edges));
                }
            }
        }
        next.chain_key = chain_key;
        next.excluded_pools = excluded_pools;
        next.topologies = topologies;
        next.pool_order = pool_order;
        Ok(Some(next))
    }
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PathQuote {
    pub amount_in: Amount,
    pub edges: Vec<Edge>,
    pub tokens: Vec<String>,
    pub amount_out: Amount,
}
/// All fees must be bound to the same full request, view and price source,
/// in buy atoms for ExactIn or sell atoms for ExactOut. The callback receives
/// paths in gross order and may return fees for a prefix of at least two paths.
/// Return None when even one requested path cannot be priced under those
/// conditions.
pub type CandidateCosts<'a, Q> = dyn FnMut(&[&Q]) -> Result<Option<Vec<Amount>>> + 'a;
#[derive(Clone, Copy)]
pub struct Budget {
    pub split_parts: usize,
    pub max_hops: usize,
    pub max_candidates: usize,
    pub max_expansions: usize,
}
impl Budget {
    fn valid(self) -> bool {
        xone_domain::valid_route_search_budget(
            self.max_hops,
            self.max_candidates,
            self.max_expansions,
            self.split_parts,
        )
    }
}
pub struct SearchResult {
    pub supplement: SupplementStats,
    /// Every full-order probe of a complete path lacked tick evidence.
    pub insufficient_tick_data: bool,
    /// Best retained full order when every full-order fee was available.
    pub priced_seed: Option<usize>,
    pub fee_probe_path_limit_hit: bool,
    pub fee_probe_deadline_hit: bool,
    pub excluded_pools: BTreeMap<String, String>,
    pub candidate_limit_dropped: usize,
    pub search_work_limit_hit: bool,
    pub pool_limit_hit: bool,
    pub traversal_limit_hit: bool,
    pub traversal: Option<xone_protocol_math::work_budget::TraversalUsage>,
    pub candidates: Candidates<PathQuote>,
    /// Proposed input per candidate index from the capacity pass.
    pub split_seed: Vec<(usize, Amount)>,
    pub budget_exhausted: bool,
    pub refinement_deadline_hit: bool,
    pub expansions: usize,
    pub evaluations: usize,
    pub prefix_evaluations: usize,
    pub max_labels_per_token: usize,
    pub dropped_labels: usize,
}
pub const EXACT_IN_SEARCH_STRATEGY: &str = "FORWARD_TOKEN_BEAM_V47";
pub const MAX_CAPACITY_REFINEMENT_PROBES: usize = 4;
pub const CANDIDATE_PAIR_PROBE_POLICY: &str = "BALANCED_THEN_CAPACITY_QUARTILES_BOUNDS_GAPS_TAILS_AND_GRID_EDGES";
const CAPACITY_REFINEMENT_CUTOFF: &str = "CAPACITY_REFINEMENT_CUTOFF";

#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub enum SharedState<'a> {
    Pool(&'a str),
    CurveBase(&'a str),
    BentoCurrency(&'a str, &'a str),
    Vault(&'a str),
    InfinityCurrency(&'a str, &'a str),
}

/// Resource access in the ordered pool replay. False describes a read-only
/// dependency, which can be shared with another reader.
pub fn route_state_access<'a>(
    edges: &'a [Edge],
    lookup: impl Fn(&str) -> Option<&'a Pool>,
) -> BTreeMap<SharedState<'a>, bool> {
    let mut resources = BTreeMap::new();
    for edge in edges {
        resources.insert(SharedState::Pool(&edge.pool_id), true);
        let Some(pool) = lookup(&edge.pool_id) else {
            continue;
        };
        if let Some(state) = &pool.multi_asset {
            if let Some(meta) = &state.curve_meta {
                *resources.entry(SharedState::CurveBase(&meta.base_pool)).or_insert(false)
                    |= exact_out::curve_meta_underlying_edge(edge);
            }
            if state.managed_v2.is_some() {
                resources.insert(SharedState::Vault(&state.vault), true);
            }
        }
        for token in [&pool.token0, &pool.token1] {
            if let Some(state) = &pool.trident_constant_product {
                resources.insert(SharedState::BentoCurrency(&state.bento_box.address, token), true);
            }
            if let Some(state) = &pool.infinity_bin {
                resources.insert(SharedState::InfinityCurrency(&state.manager, token), true);
            }
        }
        // Transferring a managed BPT also updates its issuer's wallet
        // accounting through pools that do not belong to the issuer's vault.
        let token_in = edge.from_token.as_deref().unwrap_or(if edge.zero_for_one {
            &pool.token0
        } else {
            &pool.token1
        });
        for token in [token_in, edge.to.as_str()] {
            if let Some(state) = lookup(token).and_then(|issuer| issuer.multi_asset.as_ref()) {
                if state.managed_v2.is_some() {
                    resources.insert(SharedState::Pool(token), true);
                    resources.insert(SharedState::Vault(&state.vault), true);
                }
            }
        }
    }
    resources
}

/// Two routes interact when either changes a resource used by both.
pub fn route_state_conflicts(
    left: &BTreeMap<SharedState<'_>, bool>,
    right: &BTreeMap<SharedState<'_>, bool>,
) -> bool {
    left.iter().any(|(resource, writes)| {
        right.get(resource).is_some_and(|other_writes| *writes || *other_writes)
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SplitFamily<'a> {
    General,
    /// A pinned V3-only route also participates in General allocations.
    DeployedV3(&'a str),
    PancakeV2,
    Volatile {
        chain: &'a str,
        factory_code: &'a str,
        implementation_code: &'a str,
    },
}

impl<'a> SplitFamily<'a> {
    pub fn group(self) -> Self {
        if matches!(self, Self::DeployedV3(_)) { Self::General } else { self }
    }

    pub fn accepts(self, candidate: Option<Self>) -> bool {
        match candidate {
            Some(Self::DeployedV3(key)) => match self {
                Self::General | Self::DeployedV3(_) => true,
                Self::PancakeV2 => key == "evm:56",
                Self::Volatile { chain, .. } => key == chain,
            },
            _ => candidate == Some(self),
        }
    }

    pub fn compatible(self, other: Self) -> bool {
        self.group().accepts(Some(other)) || other.group().accepts(Some(self))
    }
}

/// Compare verified two-route splits with the full order and any retained cover.
fn best_disjoint_pair<'a, 'p>(
    fallback: Option<(&'a [Edge], &Amount)>,
    retained: &'a BTreeMap<Vec<Edge>, Amount>,
    candidates: impl Iterator<Item = (&'a [Edge], &'a Amount)>,
    pools: &BTreeMap<String, Pool>,
    (target, max_total, parts): (&'a Amount, Option<&Amount>, usize),
    split_family: impl Fn(&[Edge]) -> Option<SplitFamily<'p>>,
    other_slots: usize,
    requires_first: impl Fn(&[Edge]) -> bool,
    improves: impl Fn(&Amount, &Amount) -> bool,
    check_deadline: impl Fn() -> Result<bool>,
    mut quote: impl FnMut(&[Edge], &Amount) -> Result<Option<Amount>>,
) -> Result<(Option<BTreeMap<Vec<Edge>, Amount>>, bool)> {
    let half = &target.0 / 2u8;
    if half.is_zero() || other_slots == 0 {
        return Ok((None, false));
    }
    let routes = fallback.into_iter().map(|(edges, _)| (edges, target))
        .chain(candidates.take(MAX_SPLIT_CAPACITY_ROUTES))
        .map(|(edges, capacity)| {
            let family = split_family(edges);
            let eligible = !capacity.0.is_zero() && family.is_some();
            (
                edges,
                capacity,
                eligible.then(|| route_state_access(edges, |id| pools.get(id))),
                requires_first(edges),
                family,
            )
        })
        .collect::<Vec<_>>();
    let amount_bits = if pools.values().next().is_some_and(|pool| pool.chain_key.starts_with("solana:")) {
        64
    } else {
        256
    };
    let mut quotes = BTreeMap::<(&[Edge], Amount), Option<Amount>>::new();
    let mut cached_quote = |edges: &'a [Edge], amount: &Amount| -> Result<Option<Amount>> {
        match quotes.entry((edges, amount.clone())) {
            std::collections::btree_map::Entry::Occupied(entry) => Ok(entry.get().clone()),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let price = quote(edges, amount)?.filter(|price| !price.0.is_zero());
                Ok(entry.insert(price).clone())
            }
        }
    };
    let fundable = |total: &Amount| total.0.bits() <= amount_bits && max_total.is_none_or(|limit| total <= limit);
    let mut best_amount = fallback.map(|(_, amount)| amount.clone());
    if !retained.is_empty() {
        let mut total = Amount::zero();
        let mut priced = true;
        for (edges, quantity) in retained {
            if !check_deadline()? {
                return Ok((None, false));
            }
            let Some(price) = cached_quote(edges, quantity)? else {
                priced = false;
                break;
            };
            total.0 += price.0;
        }
        if priced && fundable(&total) && best_amount.as_ref().is_none_or(|best| improves(&total, best)) {
            best_amount = Some(total);
        }
    }
    let first_other = usize::from(fallback.is_some());
    let fallback_pairs = (1..routes.len()).take_while(|_| fallback.is_some()).map(|right| (0, right));
    let other_pairs = (first_other + 1..routes.len())
        .flat_map(|right| (first_other..right).map(move |left| (left, right)));
    let pairs = fallback_pairs.chain(other_pairs.take_while(|_| other_slots >= 2));
    let mut best = None;
    let mut price_pair = |left: usize, right: usize, left_amount: &num_bigint::BigUint| -> Result<()> {
        let left_amount = Amount(left_amount.clone());
        let right_amount = Amount(&target.0 - &left_amount.0);
        let Some(left_price) = cached_quote(routes[left].0, &left_amount)? else {
            return Ok(());
        };
        let Some(right_price) = cached_quote(routes[right].0, &right_amount)? else {
            return Ok(());
        };
        let total = Amount(&left_price.0 + &right_price.0);
        if fundable(&total) && best_amount.as_ref().is_none_or(|best| improves(&total, best)) {
            best_amount = Some(total);
            best = Some(BTreeMap::from([
                (routes[left].0.to_vec(), left_amount),
                (routes[right].0.to_vec(), right_amount),
            ]));
        }
        Ok(())
    };
    let one = num_bigint::BigUint::from(1u8);
    let last = &target.0 - &one;
    let upper_half = &target.0 - &half;
    let mut alternative_amounts = Vec::new();
    let mut unpriced_gaps = Vec::new();
    let mut comparisons_limited = false;
    for (checks, (left, right)) in pairs.enumerate() {
        if !check_deadline()? {
            return Ok((best, comparisons_limited));
        }
        if checks == MAX_SPLIT_CAPACITY_CHECKS {
            comparisons_limited = true;
            break;
        }
        let (_, left_capacity, Some(left_access), left_first, left_family) = &routes[left] else {
            continue;
        };
        let (_, right_capacity, Some(right_access), right_first, right_family) = &routes[right] else {
            continue;
        };
        if !left_family.zip(*right_family).is_some_and(|(a, b)| a.compatible(b))
            || (*left_first && *right_first) || route_state_conflicts(left_access, right_access) {
            continue;
        }
        let min = (&target.0 - (&right_capacity.0).min(&target.0)).max(one.clone());
        let max = (&left_capacity.0).min(&last);
        if &min > max {
            unpriced_gaps.push((left, right, max.clone(), min));
            continue;
        }
        // First compare the closest-to-balanced integer allocations of every
        // eligible pair, so extra probes cannot crowd out later pairs.
        let high = (&upper_half).clamp(&min, max);
        let low = (&half).clamp(&min, max);
        price_pair(left, right, high)?;
        if high != low {
            price_pair(left, right, low)?;
        }
        if &min < max {
            alternative_amounts.push((left, right, min, max.clone()));
        }
    }
    for &(left, right, ref min, ref max) in &alternative_amounts {
        if !check_deadline()? {
            break;
        }
        // A shallow pool can improve a small portion without improving an
        // even split. Use the legal interval to price skewed integer sizes.
        let quarter = (max - min) / 4u8;
        for amount in [&(min + &quarter), &(max - &quarter), min, max] {
            price_pair(left, right, amount)?;
        }
    }
    for (left, right, lower, upper) in unpriced_gaps {
        if !check_deadline()? {
            break;
        }
        // Each recorded capacity is a fill that was observed. A slightly
        // larger probe can complete the order when both fills fall short.
        for amount in [(&lower + &upper) / 2u8, lower, upper] {
            price_pair(left, right, &amount)?;
        }
    }
    // A shallow pool can win strictly between a boundary and the first
    // quartile. Only spend extra probes if pruning could hide that pool
    // from allocation. Finish each scale across pairs before going finer.
    if routes.len() - first_other > other_slots {
        for divisor in [8u8, 16] {
            for &(left, right, ref min, ref max) in &alternative_amounts {
                if !check_deadline()? {
                    return Ok((best, comparisons_limited));
                }
                let offset = (max - min) / divisor;
                if offset.is_zero() {
                    continue;
                }
                price_pair(left, right, &(min + &offset))?;
                price_pair(left, right, &(max - &offset))?;
            }
        }
        // A fixed tail fraction can miss the first profitable grid shard.
        // Cumulative floors give different sizes in the two execution orders
        // when the total has a remainder. The quote cache charges each route
        // and quantity only once, including overlaps with earlier probes.
        let first = &target.0 / parts;
        let last = &target.0 * (parts - 1) / parts;
        for (left, right, min, max) in alternative_amounts {
            if !check_deadline()? {
                break;
            }
            let (_, _, _, left_first, _) = &routes[left];
            let (_, _, _, right_first, _) = &routes[right];
            for boundary in [&first, &last] {
                if !right_first && boundary >= &min && boundary <= &max {
                    price_pair(left, right, boundary)?;
                }
                if !left_first {
                    let reverse = &target.0 - boundary;
                    if reverse >= min && reverse <= max {
                        price_pair(left, right, &reverse)?;
                    }
                }
            }
        }
    }
    Ok((best, comparisons_limited))
}

#[test]
fn grid_edge_probes_respect_execution_order_and_cache_repeated_quotes() {
    let routes = ["a", "b", "c"].map(|pool| vec![Edge {
        pool_id: pool.into(), protocol: "uniswap-v2".into(), from_token: None,
        to: "buy".into(), zero_for_one: true, orca_two_hop: false,
    }]);
    let amount = |n: u32| Amount(n.into());
    let target = amount(101);
    // For twenty parts the nonempty grid edges in order are 5 and 95.
    // The complements in the opposite order are 96 and 6.
    for (first, desired) in [("a", 5), ("a", 95), ("b", 6), ("b", 96)] {
        let mut seen = BTreeSet::new();
        let (cover, limited) = best_disjoint_pair(
            Some((&routes[0], &target)),
            &BTreeMap::new(),
            routes[1..].iter().map(|route| (route.as_slice(), &target)),
            &BTreeMap::new(),
            (&target, None, 20),
            |_| Some(SplitFamily::General),
            1,
            |edges| edges[0].pool_id == first,
            |total, best| total > best,
            || Ok(true),
            |edges, quantity| {
                assert!(seen.insert((edges[0].pool_id.clone(), quantity.clone())));
                Ok(Some(if edges[0].pool_id == "b" && *quantity == amount(101 - desired) {
                    target.clone()
                } else {
                    quantity.clone()
                }))
            },
        ).unwrap();
        assert!(!limited);
        assert_eq!(cover.unwrap()[&routes[0]], amount(desired));
    }
}

#[test]
fn disjoint_pairs_compete_with_a_priced_capacity_cover() {
    let routes = ["a", "b", "c", "d", "e"].map(|pool| vec![Edge {
        pool_id: pool.into(), protocol: "uniswap-v2".into(), from_token: None,
        to: "buy".into(), zero_for_one: true, orca_two_hop: false,
    }]);
    let amount = |value: u32| Amount(value.into());
    let capacities = [40, 40, 40, 50, 50].map(amount);
    let retained = BTreeMap::from([
        (routes[0].clone(), amount(40)), (routes[1].clone(), amount(30)), (routes[2].clone(), amount(30)),
    ]);
    let target = amount(100);
    let expected = BTreeMap::from([(routes[3].clone(), amount(50)), (routes[4].clone(), amount(50))]);
    // This fixture models hard capacity limits. A probe above an observed
    // fill is legal, but the simulated pool must reject it when it cannot fill.
    let price = |route: &[Edge], quantity: &Amount, first_three, last_two| {
        let index = routes.iter().position(|path| path == route).unwrap();
        (quantity <= &capacities[index]).then(|| amount(if index < 3 { first_three } else { last_two }))
    };

    let exact_in = best_disjoint_pair(
        None, &retained, routes.iter().zip(&capacities).map(|(route, capacity)| (route.as_slice(), capacity)),
        &BTreeMap::new(), (&target, None, 4), |_| Some(SplitFamily::General), 5, |_| false, |a, b| a > b, || Ok(true),
        |route, quantity| Ok(price(route, quantity, 28, 45)),
    ).unwrap();
    assert_eq!(exact_in, (Some(expected.clone()), false));

    for (pair_price, input_cap, improves) in [(28, 60, true), (32, 70, false), (28, 55, false)] {
        let limit = amount(input_cap);
        let exact_out = best_disjoint_pair(
            None, &retained, routes.iter().zip(&capacities).map(|(route, capacity)| (route.as_slice(), capacity)),
            &BTreeMap::new(), (&target, Some(&limit), 4), |_| Some(SplitFamily::General), 5, |_| false, |a, b| a < b, || Ok(true),
            |route, quantity| Ok(price(route, quantity, 20, pair_price)),
        ).unwrap();
        assert_eq!(exact_out, (improves.then(|| expected.clone()), false));
    }
}

#[test]
fn disjoint_pairs_can_fill_the_gap_between_observed_capacities() {
    let routes = ["a", "b"].map(|pool| vec![Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v3".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    }]);
    let amount = |value: u32| Amount(value.into());
    let observed = [amount(55), amount(43)];
    let target = amount(100);
    let expected = BTreeMap::from([(routes[0].clone(), amount(56)), (routes[1].clone(), amount(44))]);
    for max_total in [None, Some(amount(101)), Some(amount(102))] {
        let (cover, limited) = best_disjoint_pair(
            None,
            &BTreeMap::new(),
            routes.iter().zip(&observed).map(|(route, capacity)| (route.as_slice(), capacity)),
            &BTreeMap::new(),
            (&target, max_total.as_ref(), 4),
            |_| Some(SplitFamily::General),
            2,
            |_| false,
            |a, b| a < b,
            || Ok(true),
            |route, quantity| {
                let capacity = amount(if route[0].pool_id == "a" { 56 } else { 44 });
                Ok((quantity <= &capacity).then(|| amount(51)))
            },
        ).unwrap();
        assert!(!limited);
        assert_eq!(cover, (max_total != Some(amount(101))).then(|| expected.clone()));
    }
}

/// Keep price ordering when disjoint leading probes cover the target.
/// Reject overlapping state and covers that need multiple routes to settle first.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn prioritize_split_capacity<T, P>(
    candidates: &mut [T],
    pools: &BTreeMap<String, Pool>,
    limits: (usize, usize),
    target: &Amount,
    max_input: Option<&Amount>,
    probe: impl Fn(&T) -> Option<(&Amount, &Amount)>,
    edges: impl Fn(&T) -> &[Edge],
    requires_first: impl Fn(&[Edge]) -> bool,
    check_deadline: impl Fn() -> Result<()>,
    check_partial_input: P,
) -> Result<Option<BTreeMap<Vec<Edge>, Amount>>>
where
    P: FnMut(&T, &num_bigint::BigUint, &num_bigint::BigUint) -> Result<bool>,
{
    prioritize_split_capacity_with_reason(
        candidates,
        pools,
        limits,
        target,
        max_input,
        probe,
        edges,
        requires_first,
        check_deadline,
        check_partial_input,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn prioritize_split_capacity_with_reason<T, P>(
    candidates: &mut [T],
    pools: &BTreeMap<String, Pool>,
    (limit, max_splits): (usize, usize),
    target: &Amount,
    max_input: Option<&Amount>,
    probe: impl Fn(&T) -> Option<(&Amount, &Amount)>,
    edges: impl Fn(&T) -> &[Edge],
    requires_first: impl Fn(&[Edge]) -> bool,
    check_deadline: impl Fn() -> Result<()>,
    mut check_partial_input: P,
    mut termination: Option<&mut SplitCapacityTermination>,
) -> Result<Option<BTreeMap<Vec<Edge>, Amount>>>
where
    P: FnMut(&T, &num_bigint::BigUint, &num_bigint::BigUint) -> Result<bool>,
{
    let limit = limit.min(candidates.len());
    let cover_limit = limit.min(max_splits);
    if cover_limit <= 1 {
        return Ok(None);
    }
    let promote = |candidates: &mut [T], cover: &BTreeMap<Vec<Edge>, Amount>| {
        candidates.sort_by_key(|candidate| !cover.contains_key(edges(candidate)));
    };
    let disjoint_cover = |probes: &mut dyn Iterator<Item = &T>, allow_shrunk_final, reprice: &mut P| {
        let mut used = BTreeMap::new();
        let mut total = num_bigint::BigUint::default();
        let mut used_input = num_bigint::BigUint::default();
        let mut selected = BTreeMap::new();
        let mut has_first_only = false;
        for candidate in probes {
            check_deadline()?;
            let Some((amount, input)) = probe(candidate) else {
                continue;
            };
            if amount.0.is_zero()
                || (selected.len() + 1 == cover_limit && &total + &amount.0 < target.0)
            {
                continue;
            }
            let route = edges(candidate);
            let first_only = requires_first(route);
            if first_only && has_first_only {
                continue;
            }
            let resources = route_state_access(route, |id| pools.get(id));
            if route_state_conflicts(&resources, &used) {
                continue;
            }
            if let Some(cap) = max_input {
                let next_input = &used_input + &input.0;
                if next_input > cap.0 {
                    if !(allow_shrunk_final
                        && used_input < cap.0
                        && !selected.is_empty()
                        && &total + &amount.0 > target.0)
                    {
                        continue;
                    }
                    if !reprice(candidate, &(&target.0 - &total), &(&cap.0 - &used_input))? {
                        continue;
                    }
                }
                used_input = next_input;
            }
            used.extend(resources);
            has_first_only |= first_only;
            let shard = amount.0.clone().min(&target.0 - &total);
            total += &shard;
            selected.insert(route.to_vec(), Amount(shard));
            if total == target.0 {
                return Ok(Some(selected));
            }
            if selected.len() == cover_limit {
                break;
            }
        }
        Ok(None)
    };
    if let Some(cover) = disjoint_cover(&mut candidates[..limit].iter(), false, &mut check_partial_input)? {
        return Ok(Some(cover));
    }
    if let Some(cover) = disjoint_cover(&mut candidates.iter(), false, &mut check_partial_input)? {
        promote(candidates, &cover);
        return Ok(Some(cover));
    }
    // Prefer fully fundable capacity when no cover has been found yet.
    // A larger, unaffordable probe can still compete as the final shard.
    let funded = |&(_, input): &(&Amount, &Amount)| max_input.is_none_or(|cap| input <= cap);
    candidates.sort_by(|a, b| {
        let left = probe(a).filter(funded).map(|(amount, _)| amount);
        let right = probe(b).filter(funded).map(|(amount, _)| amount);
        right.cmp(&left)
    });
    if let Some(cover) = disjoint_cover(&mut candidates.iter(), false, &mut check_partial_input)? {
        promote(candidates, &cover);
        return Ok(Some(cover));
    }
    // A large route can use pools from several otherwise disjoint shards.
    // Give the top few capacity probes a chance to sit out the greedy pass.
    for skip in 0..limit.min(4) {
        if let Some(cover) = disjoint_cover(
            &mut candidates
                .iter()
                .enumerate()
                .filter_map(|(index, candidate)| (index != skip).then_some(candidate)),
            false,
            &mut check_partial_input,
        )? {
            promote(candidates, &cover);
            return Ok(Some(cover));
        }
    }
    let mut affordable = Vec::new();
    if max_input.is_some() {
        // A large or favorable-rate shard can spend too much of the input
        // budget to complete the order. Try cheap shards without changing
        // the capacity ordering unless they cover the target together.
        affordable = candidates
            .iter()
            .filter_map(|candidate| probe(candidate).map(|(_, input)| (input, candidate)))
            .collect();
        affordable.sort_by_key(|(input, _)| *input);
        if let Some(cover) = disjoint_cover(
            &mut affordable.iter().map(|(_, route)| *route), false, &mut check_partial_input,
        )? {
            promote(candidates, &cover);
            return Ok(Some(cover));
        }
    }
    let bounded_result = bounded_split_capacity(
        candidates.iter().enumerate().filter_map(|(path, candidate)| {
            probe(candidate).map(|(amount, input)| SplitCapacityProbe {
                path,
                amount,
                input,
                edges: edges(candidate),
                first_only: requires_first(edges(candidate)),
            })
        }),
        target,
        max_input,
        cover_limit,
        |id| pools.get(id),
        &check_deadline,
        |path, amount, available| check_partial_input(&candidates[path], amount, available),
    )?;
    if bounded_result.termination != SplitCapacityTermination::Complete {
        if let Some(report) = termination.as_mut() {
            **report = bounded_result.termination;
        }
    }
    if let Some(cover) = bounded_result.cover {
        let routes: BTreeMap<_, _> = cover
            .into_iter()
            .map(|(index, amount)| (edges(&candidates[index]).to_vec(), Amount(amount)))
            .collect();
        promote(candidates, &routes);
        return Ok(Some(routes));
    }
    if max_input.is_some() {
        let ordered = || affordable.iter().map(|(_, route)| *route);
        let mut cover = disjoint_cover(&mut candidates.iter(), true, &mut check_partial_input)?;
        if cover.is_none() {
            cover = disjoint_cover(&mut ordered(), true, &mut check_partial_input)?;
        }
        // Continue to consider routes outside the bounded combination search.
        for skip in 0..limit.min(4) {
            if cover.is_some() {
                break;
            }
            cover = disjoint_cover(
                &mut ordered()
                    .enumerate()
                    .filter_map(|(index, route)| (index != skip).then_some(route)),
                true,
                &mut check_partial_input,
            )?;
        }
        if let Some(cover) = cover {
            promote(candidates, &cover);
            return Ok(Some(cover));
        }
    }
    Ok(None)
}

#[test]
fn capacity_truncation_reserves_disjoint_shards_when_rates_overlap() {
    let edge = |id: &str| Edge {
        pool_id: id.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let shard: Amount = "50".parse().unwrap();
    let mut probes = [
        (shard.clone(), vec![edge("shared"), edge("first")]),
        (shard.clone(), vec![edge("shared"), edge("second")]),
        (shard, vec![edge("independent")]),
    ];
    prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (2, 2),
        &"100".parse().unwrap(),
        None,
        |probe| Some((&probe.0, &probe.0)),
        |probe| &probe.1,
        |_| false,
        || Ok(()),
        |_, _, _| Ok(false),
    )
    .unwrap();
    assert_eq!(probes[0].1[1].pool_id, "first");
    assert_eq!(probes[1].1[0].pool_id, "independent");

    let mut probes = [
        (
            "80".parse::<Amount>().unwrap(),
            vec![edge("first"), edge("second")],
        ),
        ("50".parse().unwrap(), vec![edge("first")]),
        ("50".parse().unwrap(), vec![edge("second")]),
    ];
    prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (2, 2),
        &"100".parse().unwrap(),
        None,
        |probe| Some((&probe.0, &probe.0)),
        |probe| &probe.1,
        |_| false,
        || Ok(()),
        |_, _, _| Ok(false),
    )
    .unwrap();
    assert_eq!(probes[0].1, [edge("first")]);
    assert_eq!(probes[1].1, [edge("second")]);

    let small: Amount = "40".parse().unwrap();
    let large: Amount = "60".parse().unwrap();
    let mut probes = [
        (small.clone(), vec![edge("first")]),
        (small.clone(), vec![edge("second")]),
        (small, vec![edge("independent")]),
        (large, vec![edge("first"), edge("second")]),
    ];
    prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (3, 2),
        &"100".parse().unwrap(),
        None,
        |probe| Some((&probe.0, &probe.0)),
        |probe| &probe.1,
        |_| false,
        || Ok(()),
        |_, _, _| Ok(false),
    )
    .unwrap();
    assert_eq!(probes[0].1, [edge("first"), edge("second")]);
    assert_eq!(probes[1].1, [edge("independent")]);
}

#[test]
fn capacity_truncation_checks_combined_exact_out_input() {
    let shard: Amount = "50".parse().unwrap();
    let cap: Amount = "100".parse().unwrap();
    let large: Amount = "80".parse().unwrap();
    let edge = |id: &str| Edge {
        pool_id: id.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let mut probes = [
        (large.clone(), large, vec![edge("first")]),
        (shard.clone(), shard.clone(), vec![edge("second")]),
        (shard.clone(), shard, vec![edge("third")]),
    ];
    prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (2, 2),
        &"100".parse().unwrap(),
        Some(&cap),
        |probe| Some((&probe.0, &probe.1)),
        |probe| &probe.2,
        |_| false,
        || Ok(()),
        |_, _, _| Ok(false),
    )
    .unwrap();
    assert_eq!(probes[0].2[0].pool_id, "second");
    assert_eq!(probes[1].2[0].pool_id, "third");

    let mut probes = [
        ("10".parse().unwrap(), "20".parse().unwrap(), vec![edge("small")]),
        ("60".parse().unwrap(), "50".parse().unwrap(), vec![edge("prefix")]),
        ("50".parse().unwrap(), "110".parse().unwrap(), vec![edge("final")]),
    ];
    prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (2, 2),
        &cap,
        Some(&cap),
        |probe| Some((&probe.0, &probe.1)),
        |probe| &probe.2,
        |_| false,
        || Ok(()),
        |candidate, remaining, available| {
            Ok(candidate.2[0].pool_id == "final"
                && *remaining == 40u32.into()
                && *available == 50u32.into())
        },
    )
    .unwrap();
    assert_eq!(probes[0].2[0].pool_id, "prefix");
    assert_eq!(probes[1].2[0].pool_id, "final");
}

#[test]
fn capacity_truncation_can_pass_multiple_overlapping_leaders() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let target: Amount = "100".parse().unwrap();
    let shard: Amount = "50".parse().unwrap();
    let leader: Amount = "70".parse().unwrap();
    let cheap: Amount = "40".parse().unwrap();
    for maximum in [None, Some(&target)] {
        let mut probes = [
            (&leader, &cheap, vec![edge("a"), edge("b"), edge("one")]),
            (&leader, &cheap, vec![edge("a"), edge("b"), edge("two")]),
            (&leader, &cheap, vec![edge("a"), edge("b"), edge("three")]),
            (&shard, &shard, vec![edge("a")]),
            (&shard, &shard, vec![edge("b")]),
        ];
        prioritize_split_capacity(
            &mut probes,
            &BTreeMap::new(),
            (2, 2),
            &target,
            maximum,
            |probe| Some((probe.0, probe.1)),
            |probe| &probe.2,
            |_| false,
            || Ok(()),
            |_, _, _| Ok(false),
        )
        .unwrap();
        assert_eq!(probes[0].2, [edge("a")]);
        assert_eq!(probes[1].2, [edge("b")]);
    }
}

#[test]
fn exact_out_capacity_reprices_an_earlier_terminal_probe_after_overlapping_paths() {
    let edge = |pool: &str| Edge {
        pool_id: pool.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let amount = |value: u32| Amount(value.into());
    let mut probes = [
        (amount(90), amount(85), vec![edge("a"), edge("b"), edge("one")]),
        (amount(89), amount(84), vec![edge("a"), edge("b"), edge("two")]),
        (amount(87), amount(82), vec![edge("a"), edge("b"), edge("three")]),
        (amount(70), amount(95), vec![edge("b")]),
        (amount(60), amount(50), vec![edge("a")]),
    ];
    let target = amount(100);
    let cover = prioritize_split_capacity(
        &mut probes,
        &BTreeMap::new(),
        (2, 2),
        &target,
        Some(&target),
        |probe| Some((&probe.0, &probe.1)),
        |probe| &probe.2,
        |_| false,
        || Ok(()),
        |candidate, remaining, available| {
            Ok(candidate.2 == [edge("b")]
                && *remaining == 40u32.into()
                && *available == 50u32.into())
        },
    )
    .unwrap()
    .unwrap();
    assert_eq!(probes[0].2, [edge("b")]);
    assert_eq!(probes[1].2, [edge("a")]);
    assert_eq!(cover.get(probes[0].2.as_slice()), Some(&amount(40)));
    assert_eq!(cover.get(probes[1].2.as_slice()), Some(&amount(60)));
}

#[test]
fn exact_out_candidate_truncation_retains_a_cover_that_can_settle_in_order() {
    let route = |pool: &str| vec![Edge {
        pool_id: pool.into(),
        protocol: "test".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    }];
    let first = route("external-a");
    let second = route("external-b");
    let ordinary = route("ordinary");
    let requires_first = |path: &[Edge]| path[0].pool_id.starts_with("external-");
    let amount = |value: u32| Amount(value.into());
    let target = amount(100);
    let max_input = amount(70);
    let mut probes = [
        (first.clone(), amount(50), amount(10)),
        (second.clone(), amount(50), amount(20)),
        (ordinary.clone(), amount(50), amount(30)),
    ];
    let pools = BTreeMap::new();
    let cover = prioritize_split_capacity(
        &mut probes,
        &pools,
        (2, 2),
        &target,
        Some(&max_input),
        |probe| Some((&probe.1, &probe.2)),
        |probe| &probe.0,
        requires_first,
        || Ok(()),
        |_, _, _| Ok(false),
    )
    .unwrap()
    .unwrap();
    let expected = BTreeMap::from([(first.clone(), amount(50)), (ordinary.clone(), amount(50))]);
    assert_eq!(cover, expected);
    assert_eq!(probes[0].0, first);
    assert_eq!(probes[1].0, ordinary);

    let (improvement, limited) = best_disjoint_pair(
        None,
        &cover,
        probes.iter().map(|(edges, capacity, _)| (edges.as_slice(), capacity)),
        &pools,
        (&target, Some(&max_input), 4),
        |_| Some(SplitFamily::General),
        2,
        requires_first,
        |total, best| total < best,
        || Ok(true),
        |edges, _| {
            Ok(probes
                .iter()
                .find(|probe| probe.0.as_slice() == edges)
                .map(|probe| probe.2.clone()))
        },
    )
    .unwrap();
    assert!(improvement.is_none());
    assert!(!limited);
}

fn retain_unique_ranked_routes<T>(
    candidates: &mut Vec<T>,
    edges: impl Fn(&T) -> &[Edge],
    capacity: impl Fn(&T) -> Option<&Amount>,
) {
    let representatives = {
        let mut best_by_route = BTreeMap::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let (_, best) = best_by_route.entry(edges(candidate)).or_insert((index, index));
            if capacity(candidate) > capacity(&candidates[*best]) {
                *best = index;
            }
        }
        best_by_route.into_values().collect::<Vec<_>>()
    };
    let mut keep = vec![false; candidates.len()];
    for (rank, largest_probe) in representatives {
        // Keep the route's best observed rate for truncation and its largest
        // usable probe for the later split-capacity pass.
        candidates.swap(rank, largest_probe);
        keep[rank] = true;
    }
    let mut keep = keep.into_iter();
    candidates.retain(|_| keep.next() == Some(true));
}

// Rate probes rank shards, but a cheaper one-hop execution may still win
// after fees. Use only already priced full fills. The best whole route has
// its own slot outside this slice; never displace a leg of a split seed.
fn reserve_direct_fill<T>(
    candidates: &mut [T],
    remaining: usize,
    fallback: Option<&[Edge]>,
    cover: &BTreeMap<Vec<Edge>, Amount>,
    edges: impl Fn(&T) -> &[Edge],
    full: impl Fn(&T) -> bool,
    compare: impl Fn(&T, &T) -> std::cmp::Ordering,
) -> Option<usize> {
    if remaining == 0
        || candidates.len() <= remaining
        || fallback.is_none_or(|path| path.len() == 1)
    {
        return None;
    }
    let direct = |candidate: &T| edges(candidate).len() == 1 && full(candidate);
    // Shard ranking can put a shallow direct pool ahead of a better whole
    // fill. Prefer the first ranked direct on equal whole-order amounts.
    let (best, _) = candidates
        .iter()
        .enumerate()
        .filter(|(_, candidate)| direct(candidate))
        .min_by(|(_, a), (_, b)| compare(a, b))?;
    if best < remaining {
        return Some(best);
    }
    let kept = &candidates[..remaining];
    let replaceable = |candidate: &T| !cover.contains_key(edges(candidate));
    // Replace a weaker whole direct first so a useful shard or continuation
    // does not lose its slot merely because it was ranked later.
    let slot = kept
        .iter()
        .enumerate()
        .filter(|(_, candidate)| direct(candidate) && replaceable(candidate))
        .max_by(|(_, a), (_, b)| compare(a, b))
        .map(|(index, _)| index)
        .or_else(|| kept.iter().rposition(replaceable))?;
    candidates.swap(slot, best);
    Some(slot)
}

#[test]
fn direct_reservation_preserves_seed_and_ignores_unfundable_probes() {
    let edge = |id: &str| Edge {
        pool_id: id.into(),
        protocol: "uniswap-v2".into(),
        from_token: None,
        to: "buy".into(),
        zero_for_one: true,
        orca_two_hop: false,
    };
    let fallback = [edge("start"), edge("finish")];
    let candidates = [
        (vec![edge("marginal")], None),
        (vec![edge("other"), edge("tail")], Some(85)),
        (vec![edge("seed")], None),
        (vec![edge("partial")], None),
        (vec![edge("worse")], Some(95)),
        (vec![edge("best")], Some(90)),
    ];
    let cover = BTreeMap::from([(candidates[2].0.clone(), "40".parse().unwrap())]);
    let reserve = |remaining: usize, whole: &[Edge]| {
        let mut rows = candidates.clone();
        let _ = reserve_direct_fill(
            &mut rows,
            remaining,
            Some(whole),
            &cover,
            |row| &row.0,
            |row| row.1.is_some(),
            |a, b| a.1.cmp(&b.1),
        );
        rows
    };
    let result = reserve(3, &fallback);
    assert_eq!(result[0], candidates[0]);
    assert_eq!(result[1], candidates[5]);
    assert_eq!(result[2], candidates[2]);
    assert_eq!(reserve(3, &fallback[..1]), candidates);
    let mut upgraded = candidates.clone();
    upgraded.swap(4, 5);
    assert_eq!(reserve(5, &fallback), upgraded);
    assert_eq!(reserve(0, &fallback), candidates);

    // An inferior full fill is replaceable before a later shard. If the
    // full fill itself is a seed leg it cannot be displaced.
    let reserve_two = |second_cost, cover: &BTreeMap<Vec<Edge>, Amount>| {
        let mut rows = [candidates[4].clone(), candidates[0].clone(), candidates[5].clone()];
        rows[2].1 = Some(second_cost);
        let _ = reserve_direct_fill(
            &mut rows,
            2,
            Some(&fallback),
            cover,
            |row| &row.0,
            |row| row.1.is_some(),
            |a, b| a.1.cmp(&b.1),
        );
        rows
    };
    let original = [candidates[4].clone(), candidates[0].clone()];
    let better = reserve_two(90, &cover);
    assert_eq!(better[0], candidates[5]);
    assert_eq!(better[1], candidates[0]);
    assert_eq!(reserve_two(95, &cover)[..2], original);
    let protected = BTreeMap::from([
        (candidates[4].0.clone(), "60".parse().unwrap()),
        (candidates[0].0.clone(), "40".parse().unwrap()),
    ]);
    assert_eq!(reserve_two(90, &protected)[..2], original);
}

fn balanced_split_probes<'a>(
    partial: &'a [Amount],
    total: &Amount,
) -> impl Iterator<Item = &'a Amount> {
    let half = &total.0 / 2u32;
    let pivot = partial.partition_point(|amount| amount.0 <= half);
    let mut below = partial[..pivot].iter().rev().peekable();
    let mut above = partial[pivot..].iter().peekable();
    std::iter::from_fn(move || match (below.peek(), above.peek()) {
        (Some(lower), Some(upper)) => {
            if &half - &lower.0 <= &upper.0 - &half {
                below.next()
            } else {
                above.next()
            }
        }
        (Some(_), None) => below.next(),
        (None, _) => above.next(),
    })
}

enum CapacityProbe<T> {
    Filled(T),
    Limit,
    BelowMinimum,
    Stop,
}

// Only complete routes at the requested amount can establish the reason.
// Smaller probes remain useful for splits, regardless of this diagnostic.
#[derive(Default)]
struct TickCoverage {
    missing: bool,
    other: bool,
}

impl TickCoverage {
    fn observe<T>(&mut self, probe: &Result<T>) {
        if matches!(probe, Err(error) if missing_ticks(error)) {
            self.missing = true;
        } else {
            self.other = true;
        }
    }

    fn insufficient(&self) -> bool {
        self.missing && !self.other
    }
}

fn missing_ticks(error: &xone_domain::Error) -> bool {
    matches!(
        error.0.as_str(),
        "V3_TICK_RANGE_INCOMPLETE"
            | "SINGLETON_TICK_RANGE_INCOMPLETE"
            | "ORCA_ARRAY_PROOF_EXHAUSTED"
            | "ORCA_ADAPTIVE_SWAP_PROOF_EXHAUSTED"
            | "RAYCLMM_ARRAY_UNPROVEN"
            | "RAYCLMM_BITMAP_EXTENSION_REQUIRED"
    )
}

fn capacity_limited(error: &xone_domain::Error) -> bool {
    missing_ticks(error) || matches!(
        error.0.as_str(),
        // Monotone amount-capacity failures. These may be retried with a
        // smaller split, while non-monotone invariant errors remain grid-only.
        "V2_SWAP_RESERVE_OVERFLOW"
            | "V2_RESERVE_OVERFLOW"
            | "V2_SWAP_INSUFFICIENT_LIQUIDITY"
            | "EXACT_OUT_LIQUIDITY_BOUND"
            | "BALANCER_MULTI_MAX_OUT_RATIO"
            | "BALANCER_MANAGED_MAX_OUT_RATIO"
            | "MANAGED_V2_MAX_OUT_RATIO"
            | "CURVE_EXACT_OUT_UNREACHABLE"
            | "PUMP_EXACT_OUT_LIQUIDITY"
            | "PUMP_AMM_EXACT_OUT_LIQUIDITY"
            | "METEORA_LIQUIDITY_EXHAUSTED"
            | "V3_MAX_STEPS"
            | "V3_PRICE_LIMIT_REACHED"
            | "V3_INPUT_INT256_RANGE"
            | "ORCA_PARTIAL_FILL"
            | "ORCA_STEP_BUDGET"
            | "ORCA_ADAPTIVE_SWAP_STEP_BUDGET"
            | "ORCA_ADAPTIVE_PARTIAL_FILL_UNSUPPORTED"
            | "ORCA_TWO_HOP_PARTIAL_FILL"
            | "RAYCLMM_INSUFFICIENT_LIQUIDITY"
            | "RAYCLMM_LIMIT_ORDER_PARTIAL"
            | "RAYCLMM_PARTIAL_FILL"
            | "RAYCLMM_STEP_BUDGET"
            | "SINGLETON_MAX_STEPS"
            | "SINGLETON_PRICE_LIMIT_REACHED"
            | "SINGLETON_INPUT_INT256_RANGE"
            | "SINGLETON_OUTPUT_INT256_RANGE"
            | "LFJ_OUT_OF_LIQUIDITY"
            | "LFJ_MAX_STEPS"
            | "INFINITY_BIN_OUT_OF_LIQUIDITY"
            | "INFINITY_BIN_PARTIAL_FILL"
            | "INFINITY_BIN_STEP_BUDGET"
            | "INFINITY_BIN_INT128_RANGE"
            | "INFINITY_BIN_AMOUNT_WIDTH"
            | "INFINITY_BIN_OUTPUT_WIDTH"
            | "INFINITY_BIN_RESERVE_OVERFLOW"
            | xone_protocol_math::curve_crypto::EXACT_IN_CAPACITY_LIMIT
            | xone_protocol_math::aerodrome::ACTUAL_OUTPUT_CAPACITY_LIMIT
            | SINGLETON_EXECUTION_AMOUNT_RANGE
    )
}

fn capacity_probe_error<T>(error: &xone_domain::Error) -> CapacityProbe<T> {
    if capacity_limited(error) {
        CapacityProbe::Limit
    } else if matches!(
        error.0.as_str(),
        "INSUFFICIENT_OUTPUT"
            | "PUMP_INSUFFICIENT_OUTPUT"
            | "PUMP_AMM_INSUFFICIENT_OUTPUT"
            | "METEORA_INSUFFICIENT_OUTPUT"
            | "SINGLETON_HOOK_INPUT_TOO_SMALL"
            | "SINGLETON_HOOK_OUTPUT_TOO_SMALL"
            | "INFINITY_BIN_ZERO_OUTPUT"
    ) {
        CapacityProbe::BelowMinimum
    } else {
        CapacityProbe::Stop
    }
}

fn refine_capacity<T>(
    filled: &Amount,
    requested: &Amount,
    mut probe: impl FnMut(&Amount) -> Result<CapacityProbe<T>>,
) -> Result<Option<(Amount, T)>> {
    let mut lower = filled.clone();
    let mut upper = requested.clone();
    let mut best = None;
    let mut probes = 0;
    for _ in 0..MAX_CAPACITY_REFINEMENT_PROBES {
        probes += 1;
        let span = &upper.0 - &lower.0;
        let step = &span >> 1usize;
        let midpoint = Amount::checked(&lower.0 + step)?;
        if midpoint <= lower || midpoint >= upper {
            break;
        }
        match probe(&midpoint)? {
            CapacityProbe::Filled(quote) => {
                lower = midpoint.clone();
                best = Some((midpoint, quote));
            }
            CapacityProbe::Limit => upper = midpoint,
            CapacityProbe::BelowMinimum => lower = midpoint,
            CapacityProbe::Stop => break,
        }
    }
    // Preserve the historical four midpoint probes exactly. Only an interval
    // with no successful probe gets two bounded quarter-upper rescue probes.
    if best.is_none() && probes == MAX_CAPACITY_REFINEMENT_PROBES {
        for _ in 0..2 {
            if (&lower.0 + 1u8) >= upper.0 {
                break;
            }
            let span = &upper.0 - &lower.0;
            let quarter = Amount::checked(&lower.0 + (&span >> 2usize))?;
            if quarter <= lower || quarter >= upper {
                break;
            }
            match probe(&quarter)? {
                CapacityProbe::Filled(quote) => {
                    best = Some((quarter.clone(), quote));
                    break;
                }
                CapacityProbe::Limit => upper = quarter,
                CapacityProbe::BelowMinimum => lower = quarter,
                CapacityProbe::Stop => break,
            }
        }
    }
    Ok(best)
}

#[test]
fn capacity_refinement_keeps_the_largest_verified_midpoint() {
    let first: Amount = "500".parse().unwrap();
    let requested: Amount = "1000".parse().unwrap();
    let limit: Amount = "820".parse().unwrap();
    let best = refine_capacity(&first, &requested, |mid| {
        Ok(if mid <= &limit {
            CapacityProbe::Filled(mid.clone())
        } else {
            CapacityProbe::Limit
        })
    }).unwrap();
    let best = best.unwrap();
    assert_eq!(best.0.to_string(), "812");
    assert_eq!(best.0, best.1);
}

#[test]
fn capacity_refinement_can_find_a_fill_below_the_smallest_grid_size() {
    let grid_minimum: Amount = "500".parse().unwrap();
    let minimum_fill: Amount = "300".parse().unwrap();
    let maximum_fill: Amount = "340".parse().unwrap();
    let best = refine_capacity(&Amount::zero(), &grid_minimum, |mid| {
        Ok(if mid < &minimum_fill {
            CapacityProbe::BelowMinimum
        } else if mid > &maximum_fill {
            CapacityProbe::Limit
        } else {
            CapacityProbe::Filled(mid.clone())
        })
    })
    .unwrap();
    assert_eq!(best.unwrap().0.to_string(), "312");
}

#[test]
fn amount_error_classification_keeps_non_monotone_v2_invariant_on_grid() {
    assert!(capacity_limited(&err("V2_SWAP_RESERVE_OVERFLOW")));
    assert!(capacity_limited(&err("V2_RESERVE_OVERFLOW")));
    assert!(capacity_limited(&err("EXACT_OUT_LIQUIDITY_BOUND")));
    assert!(!capacity_limited(&err("V2_SWAP_INVARIANT")));
    assert!(!capacity_limited(&err("PUMP_INSUFFICIENT_OUTPUT")));
    assert!(!capacity_limited(&err("PUMP_AMM_INSUFFICIENT_OUTPUT")));
    assert!(!capacity_limited(&err("METEORA_INSUFFICIENT_OUTPUT")));
    assert!(!capacity_limited(&err("METEORA_EXACT_OUT_UNDERDELIVERY")));
    assert!(matches!(
        capacity_probe_error::<Amount>(&err("PUMP_INSUFFICIENT_OUTPUT")),
        CapacityProbe::BelowMinimum
    ));
}

#[test]
fn trident_share_continuation_requires_the_same_bento_box() {
    assert!(same_trident_bento_box("bento-a", "bento-a"));
    assert!(!same_trident_bento_box("bento-a", "bento-b"));
}

#[test]
fn trident_share_prefix_is_native_only_when_unpriced() {
    assert!(is_native_only_continuation(false, false, true));
    assert!(!is_native_only_continuation(true, false, true));
    assert!(!is_native_only_continuation(false, false, false));
}

#[test]
fn capacity_refinement_rescue_probes_recover_after_four_limits() {
    use std::cell::RefCell;

    let seen = RefCell::new(Vec::new());
    let result = refine_capacity::<Amount>(&Amount::zero(), &"1000".parse().unwrap(), |mid| {
        seen.borrow_mut().push(mid.clone());
        Ok(if mid <= &"3".parse().unwrap() {
            CapacityProbe::Filled(mid.clone())
        } else {
            CapacityProbe::Limit
        })
    })
    .unwrap()
    .unwrap();
    assert_eq!(result.0, "3".parse().unwrap());
    assert_eq!(seen.borrow().len(), 6);
}

#[test]
fn capacity_refinement_keeps_the_historical_first_four_points() {
    use std::cell::RefCell;

    let seen = RefCell::new(Vec::new());
    let result = refine_capacity::<Amount>(&Amount::zero(), &"1000".parse().unwrap(), |mid| {
        seen.borrow_mut().push(mid.to_string());
        Ok(CapacityProbe::Limit)
    })
    .unwrap();
    assert!(result.is_none());
    assert_eq!(&seen.borrow()[..4], ["500", "250", "125", "62"]);
    assert!(seen.borrow().len() <= 6);
}

struct PathPrefix {
    tokens: Vec<String>,
    edges: Vec<Edge>,
    score: Option<PrefixScore>,
}

fn can_finish_prefix_as_native_pair(edges: &[Edge]) -> bool {
    edges.last().is_some_and(|edge| {
        edge.from_token.is_none()
            && !edge.orca_two_hop
            && xone_domain::orca::supports_swap_profile(&edge.protocol)
    }) && !edges.len().checked_sub(2).is_some_and(|i| edges[i].orca_two_hop)
}

fn same_trident_bento_box(first: &str, second: &str) -> bool {
    first == second
}

fn is_native_only_continuation(rate_is_some: bool, native_pair: bool, trident_shares: bool) -> bool {
    !rate_is_some && (native_pair || trident_shares)
}

#[derive(Default)]
struct PrefixScore {
    rate: Option<(Amount, Amount)>,
    full_order_output: Option<Amount>,
    limited: bool,
}

struct ContinuationProbe<'a> {
    token: &'a str,
    stable: bool,
    pool: &'a str,
    full_amount: Option<&'a Amount>,
    rate: Option<(&'a Amount, &'a Amount)>,
    native_only: bool,
}

// Probe one continuation even when terminal pools fill a multi-pool beam.
// This is a provisional slot: only complete paths compete for the final cap.
fn continuation_slots(limit: usize, terminals: usize, full_terminal: bool) -> usize {
    if limit == 1 && full_terminal {
        0
    } else {
        limit - terminals.min(limit - 1)
    }
}

// Resolve deeper hops first so a discarded child cannot win its parent's
// slot. Compare only end-to-end amounts, never different intermediate mints.
fn retain_completed_pools<T, Q>(
    graph: &Graph,
    candidates: &mut Vec<T>,
    execution: &SearchExecution<'_>,
    reverse: bool,
    edges: impl Fn(&T) -> &[Edge],
    full: impl Fn(&T) -> Option<&Q>,
    compare_full: impl Fn(&Q, &Q) -> std::cmp::Ordering,
    compare_probe: impl Fn(&T, &T) -> std::cmp::Ordering,
    ranking: &gas_ranking::Ranking,
) -> Result<bool> {
    let Some(limit) = execution.max_pools_per_hop else {
        return Ok(false);
    };
    if candidates.len() <= limit {
        return Ok(false);
    }
    let mut keep = vec![true; candidates.len()];
    let hops = candidates.iter().map(|p| edges(p).len()).max().unwrap_or(0);
    for depth in (0..hops).rev() {
        execution.check_deadline()?;
        let mut groups = BTreeMap::new();
        for (index, candidate) in candidates.iter().enumerate() {
            let path = edges(candidate);
            if !keep[index] || path.len() <= depth {
                continue;
            }
            let step = |i: usize| &path[if reverse { path.len() - 1 - i } else { i }];
            // Pairing an Orca hop can change the instruction flag on a
            // previous edge, but does not create another physical pool slot.
            let prefix = (0..depth)
                .map(|i| {
                    let e = step(i);
                    (&e.pool_id, &e.from_token, &e.to)
                })
                .collect::<Vec<_>>();
            groups
                .entry(prefix)
                .or_insert_with(Vec::new)
                .push((index, &step(depth).pool_id, path.len() == depth + 1));
        }
        for mut group in groups.into_values().filter(|g| g.len() > limit) {
            execution.check_deadline()?;
            let best = |terminal_only: bool| {
                group
                    .iter()
                    .filter(|(_, _, terminal)| !terminal_only || *terminal)
                    .filter_map(|&(i, pool, terminal)| {
                        full(&candidates[i]).map(|quote| (quote, pool, terminal))
                    })
                    .min_by(|a, b| compare_full(a.0, b.0).then_with(|| b.2.cmp(&a.2)))
                    .map(|row| row.1)
            };
            let mut selected = BTreeSet::new();
            // If every full order was priced, protect the economic winner
            // before the gross fallback. Otherwise keep the direct priority.
            if ranking.applied() {
                let priced = group.iter()
                    .filter(|(i, _, _)| full(&candidates[*i]).is_some())
                    .min_by(|a, b| ranking.compare(edges(&candidates[a.0]), edges(&candidates[b.0]))
                        .then_with(|| b.2.cmp(&a.2)));
                selected.extend(priced.map(|row| row.1));
            } else {
                selected.extend(best(true));
            }
            if selected.len() < limit {
                selected.extend(best(false));
            }
            if ranking.applied() && selected.len() < limit {
                selected.extend(best(true));
            }
            if selected.len() < limit {
                group.sort_by(|a, b| compare_probe(&candidates[a.0], &candidates[b.0]));
                // Without a fundable whole order, fast terminal shards may
                // lack enough combined capacity. Keep a completed continuation
                // available for the subsequent split-capacity check.
                if selected.is_empty() {
                    if let Some((_, pool, _)) = group.iter().find(|row| !row.2) {
                        selected.insert(*pool);
                    }
                } else {
                    // Preserve the leading marginal shard before considering
                    // alternate full fills. Without any full fill, the existing
                    // capacity search still needs the original probe order.
                    if let Some(&(i, pool, _)) = group.first() {
                        if full(&candidates[i]).is_none() {
                            selected.insert(pool);
                        }
                    }
                    if selected.len() < limit {
                        let mut preferred = diversity::Preferred::default();
                        for &(i, pool, _) in &group {
                            execution.check_deadline()?;
                            if full(&candidates[i]).is_none() { continue; }
                            let path = edges(&candidates[i]);
                            if selected.contains(pool) {
                                preferred.cover(graph, path);
                            } else {
                                preferred.consider(graph, path, i);
                            }
                        }
                        for i in preferred.slots(limit - selected.len()) {
                            let path = edges(&candidates[i]);
                            selected.insert(&path[if reverse { path.len() - 1 - depth } else { depth }].pool_id);
                        }
                    }
                }
                for &(_, pool, _) in &group {
                    if selected.len() == limit {
                        break;
                    }
                    selected.insert(pool);
                }
            }
            for (i, pool, _) in group {
                keep[i] = selected.contains(pool);
            }
        }
    }
    let limited = keep.contains(&false);
    let mut keep = keep.into_iter();
    candidates.retain(|_| keep.next() == Some(true));
    Ok(limited)
}

fn retain_continuation_pools<'a>(
    graph: &Graph,
    probes: impl Iterator<Item = ContinuationProbe<'a>>,
    terminal_pools: &BTreeSet<&str>,
    limit: usize,
    exact_out: bool,
) -> (BTreeSet<String>, bool) {
    let mut groups = BTreeMap::<&str, Vec<_>>::new();
    let mut tokens = Vec::new();
    let mut pools = BTreeSet::new();
    let mut selected = BTreeSet::new();
    for probe in probes {
        // A multi-asset pool may also reach an intermediate token. Its
        // terminal edge already occupies the physical slot at this prefix.
        // All completed routes still compete in retain_completed_pools.
        if terminal_pools.contains(probe.pool) {
            selected.insert(probe.pool);
            continue;
        }
        pools.insert(probe.pool);
        groups
            .entry(probe.token)
            .or_insert_with(|| {
                tokens.push(probe.token);
                Vec::new()
            })
            .push(probe);
    }
    let truncated = pools.len() > limit;
    if !truncated || limit == 0 {
        if !truncated {
            selected.extend(pools);
        }
        return (selected.into_iter().map(str::to_owned).collect(), truncated);
    }
    // No cross-token amount comparison. Prefer distinct-neighbor reach
    // when not all intermediate assets can be explored.
    tokens.sort_by_cached_key(|token| std::cmp::Reverse((
        graph.degree(token),
        groups[token].iter().any(|p| p.stable),
    )));
    let mut groups = tokens
        .into_iter()
        .map(|token| {
            let mut probes = groups.remove(token).unwrap_or_default();
            // Amounts from different intermediate tokens have unrelated units.
            // Rank within one token before distributing the physical pool slots.
            probes.sort_by(|a, b| match (a.rate, b.rate) {
                (Some(a), Some(b)) => compare_output_rates(a, b),
                _ => b
                    .rate
                    .is_some()
                    .cmp(&a.rate.is_some())
                    .then_with(|| b.native_only.cmp(&a.native_only)),
            });
            let best_full = probes
                .iter()
                .enumerate()
                .filter_map(|(index, probe)| probe.full_amount.map(|amount| (index, amount)))
                .min_by(|(a_index, a), (b_index, b)| {
                    (if exact_out { a.cmp(b) } else { b.cmp(a) }).then_with(|| a_index.cmp(b_index))
                });
            if let Some((index, _)) = best_full {
                probes[..=index].rotate_right(1);
            }
            let mut seen = BTreeSet::new();
            probes.retain(|probe| seen.insert(probe.pool));
            if let Some(index) = probes
                .iter()
                .position(|probe| probe.native_only)
                .filter(|&index| index > 1)
            {
                probes[1..=index].rotate_right(1);
            }
            let retained = if probes.get(1).is_some_and(|p| p.native_only || p.rate.is_some() && p.full_amount.is_none()) {
                2
            } else {
                1
            };
            if let Some(index) = probes.iter().position(|p| p.stable).filter(|&i| i > retained) {
                probes[retained..=index].rotate_right(1);
            }
            probes.into_iter()
        })
        .collect::<VecDeque<_>>();
    let capacity = selected.len() + limit;
    while let Some(mut group) = groups.pop_front() {
        if let Some(probe) = group.find(|probe| !selected.contains(probe.pool)) {
            selected.insert(probe.pool);
            if selected.len() == capacity {
                break;
            }
            groups.push_back(group);
        }
    }
    (selected.into_iter().map(str::to_owned).collect(), true)
}

pub fn compare_output_rates(
    (out_a, in_a): (&Amount, &Amount),
    (out_b, in_b): (&Amount, &Amount),
) -> std::cmp::Ordering {
    (&out_b.0 * &in_a.0).cmp(&(&out_a.0 * &in_b.0))
}
/// Funds of an indicative sequential path. Intermediate credits return to
/// sender; only the final hop credits recipient. No execution approval implied.
#[derive(Clone, Copy, Debug)]
pub struct Funds<'a> {
    pub sender: &'a str,
    pub recipient: &'a str,
}
pub fn evaluate_path(
    pools: &mut BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
) -> Result<Amount> {
    evaluate_path_context(pools, path, input, None)
}
pub fn evaluate_path_with_funds(
    pools: &mut BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Funds<'_>,
) -> Result<Amount> {
    evaluate_path_context(pools, path, input, Some(funds))
}
fn evaluate_path_context(
    pools: &mut BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<Amount> {
    xone_domain::validate_pool_dependencies(pools.values())?;
    validate_exact_in_funds(has_managed_v2(pools), funds)?;
    let blocked = exact_in_unavailable(pools)?;
    let (output, next_pools) =
        replay_exact_in(
            ReplayPools::Borrowed(pools),
            &blocked,
            path,
            input,
            funds,
            None,
            &Default::default(),
            None,
        )?;
    *pools = next_pools;
    Ok(output)
}

/// Replay against disposable allocation state. A failed leg drops that state.
pub fn evaluate_path_owned(
    pools: BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<(Amount, BTreeMap<String, Pool>)> {
    replay_owned_with_amounts(pools, path, input, funds, None)
}

fn replay_owned_with_amounts(
    pools: BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
    amounts: Option<&mut ExactInAmountTrace>,
) -> Result<(Amount, BTreeMap<String, Pool>)> {
    xone_domain::validate_pool_dependencies(pools.values())?;
    validate_exact_in_funds(has_managed_v2(&pools), funds)?;
    let blocked = exact_in_unavailable(&pools)?;
    replay_exact_in(
        ReplayPools::Owned(pools),
        &blocked,
        path,
        input,
        funds,
        amounts,
        &Default::default(),
        None,
    )
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExactInAmountTrace {
    pub amounts: Vec<Amount>,
    pub amount_units: Vec<&'static str>,
    /// Transfer fees keyed by the index of the sending hop.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub intermediate_transfer_fees: BTreeMap<usize, Amount>,
}

pub fn evaluate_path_owned_with_trace(
    pools: BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
) -> Result<(ExactInAmountTrace, BTreeMap<String, Pool>)> {
    let mut trace = exact_in_amount_trace(&pools, path, input);
    let (output, next) = replay_owned_with_amounts(pools, path, input, funds, Some(&mut trace))?;
    if trace.amounts.len() != trace.amount_units.len() || trace.amounts.last() != Some(&output) {
        return Err(err("EXECUTION_ALLOCATION_MISMATCH"));
    }
    Ok((trace, next))
}

pub fn exact_in_amount_trace(
    pools: &BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
) -> ExactInAmountTrace {
    let capacity = path.len().max(1) + 1;
    let mut amount_units = Vec::with_capacity(capacity);
    amount_units.push("token-atom");
    amount_units.extend(path.windows(2).map(|pair| {
        let current = pools
            .get(&pair[0].pool_id)
            .and_then(|pool| pool.trident_constant_product.as_ref());
        let next = pools
            .get(&pair[1].pool_id)
            .and_then(|pool| pool.trident_constant_product.as_ref());
        if current
            .zip(next)
            .is_some_and(|(current, next)| current.bento_box == next.bento_box)
        {
            "bentobox-share"
        } else {
            "token-atom"
        }
    }));
    amount_units.push("token-atom");
    let mut amounts = Vec::with_capacity(capacity);
    amounts.push(input.clone());
    ExactInAmountTrace {
        amounts,
        amount_units,
        intermediate_transfer_fees: BTreeMap::new(),
    }
}

fn has_managed_v2(pools: &BTreeMap<String, Pool>) -> bool {
    pools.values().any(|p| {
        p.multi_asset
            .as_ref()
            .is_some_and(|s| s.managed_v2.is_some())
    })
}

pub struct ExactInSnapshot<'a> {
    scope: ProbeScope<'a>,
    blocked: BTreeMap<String, String>,
    funds: ProbeFunds<'a>,
}

/// A snapshot prepared once for optimizer replays. The source bank is checked
/// completely here. Individual replays borrow only the route scope and the
/// one-hop shared-state neighbours indexed below.
pub struct PreparedExactInSnapshot {
    scope: PreparedScopeIndex,
    blocked: BTreeMap<String, String>,
    funds: PreparedFundChecks,
}

impl PreparedExactInSnapshot {
    pub fn new(pools: &BTreeMap<String, Pool>, funds: Option<Funds<'_>>) -> Result<Self> {
        Self::from_owned(pools.clone(), funds)
    }

    pub fn from_owned(pools: BTreeMap<String, Pool>, funds: Option<Funds<'_>>) -> Result<Self> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        validate_exact_in_funds(has_managed_v2(&pools), funds)?;
        let blocked = exact_in_unavailable(&pools)?;
        let scope = PreparedScopeIndex::new(pools);
        let funds = prepared_fund_checks(scope.pools(), funds);
        Ok(Self { scope, blocked, funds })
    }

    pub fn scope_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a [Edge]>,
    ) -> BTreeMap<String, Pool> {
        self.scope.scope_for_paths(paths)
    }

    pub fn allocation_scope<'a>(
        &self,
        paths: impl Iterator<Item = &'a [Edge]> + Clone,
    ) -> ReplayScope<'_, Self> {
        self.scope.allocation(self, paths)
    }

    pub fn probe_scope(&self, path: &[Edge]) -> ReplayScope<'_, Self> {
        let pools = self.scope_for_paths([path]);
        let blocked = self.blocked_for_scope(&pools);
        ReplayScope::probe(self, pools, blocked)
    }

    pub fn blocked_for_scope(
        &self,
        pools: &BTreeMap<String, Pool>,
    ) -> BTreeMap<String, String> {
        self.blocked
            .iter()
            .filter(|(pool_id, _)| pools.contains_key(*pool_id))
            .map(|(pool_id, reason)| (pool_id.clone(), reason.clone()))
            .collect()
    }

    pub fn replay_owned(
        &self,
        pools: BTreeMap<String, Pool>,
        path: &[Edge],
        input: &Amount,
        funds: Option<Funds<'_>>,
        amounts: Option<&mut ExactInAmountTrace>,
    ) -> Result<(Amount, BTreeMap<String, Pool>)> {
        let blocked = self.check_scope(&pools)?;
        self.replay_owned_with_blocked(pools, &blocked, path, input, funds, amounts)
    }

    fn check_scope(&self, pools: &BTreeMap<String, Pool>) -> Result<BTreeMap<String, String>> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        let mut blocked = exact_in_unavailable(pools)?;
        for (pool_id, reason) in &self.blocked {
            if pools.contains_key(pool_id) {
                blocked.entry(pool_id.clone()).or_insert_with(|| reason.clone());
            }
        }
        Ok(blocked)
    }

    pub fn replay_owned_with_blocked(
        &self,
        pools: BTreeMap<String, Pool>,
        blocked: &BTreeMap<String, String>,
        path: &[Edge],
        input: &Amount,
        funds: Option<Funds<'_>>,
        amounts: Option<&mut ExactInAmountTrace>,
    ) -> Result<(Amount, BTreeMap<String, Pool>)> {
        replay_exact_in(
            ReplayPools::Owned(pools),
            blocked,
            path,
            input,
            funds,
            amounts,
            &std::cell::Cell::default(),
            Some(&self.funds),
        )
    }
}

pub(crate) struct PreparedScopeIndex {
    pools: BTreeMap<String, Pool>,
    shared: BTreeMap<String, BTreeSet<String>>,
    managed: bool,
    cache: replay_scope::ScopeCache,
}

impl PreparedScopeIndex {
    pub(crate) fn new(pools: BTreeMap<String, Pool>) -> Self {
        let shared = build_shared_index(pools.values());
        let managed = has_managed_v2(&pools);
        Self { pools, shared, managed, cache: Default::default() }
    }

    pub(crate) fn pools(&self) -> &BTreeMap<String, Pool> {
        &self.pools
    }

    pub(crate) fn scope_for_paths<'a>(
        &self,
        paths: impl IntoIterator<Item = &'a [Edge]>,
    ) -> BTreeMap<String, Pool> {
        scoped_pools(&self.pools, &self.shared, paths)
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect()
    }
}

fn scoped_pools<'bank: 'scope, 'scope, 'path: 'scope>(
    pools: &'bank BTreeMap<String, Pool>,
    shared: &'scope BTreeMap<String, BTreeSet<String>>,
    paths: impl IntoIterator<Item = &'path [Edge]>,
) -> impl Iterator<Item = &'bank Pool> + 'scope {
    let mut ids = BTreeSet::new();
    for path in paths {
        for edge in path {
            ids.insert(edge.pool_id.as_str());
            if let Some(pool) = pools.get(&edge.pool_id) {
                for token in [
                    edge.from_token.as_deref(),
                    Some(edge.to.as_str()),
                    Some(pool.token0.as_str()),
                    Some(pool.token1.as_str()),
                ] {
                    if let Some(token) = token.filter(|token| {
                        pools
                            .get(*token)
                            .and_then(|p| p.multi_asset.as_ref())
                            .is_some_and(|s| s.managed_v2.is_some())
                    }) {
                        ids.insert(token);
                    }
                }
            }
        }
    }
    // Expand exactly one hop after adding route pools and BPT issuers.
    let seeds = ids.iter().copied().collect::<Vec<_>>();
    for id in seeds {
        if let Some(pool) = pools.get(id) {
            for key in shared_keys(pool) {
                if let Some(neighbors) = shared.get(&key) {
                    ids.extend(neighbors.iter().map(String::as_str));
                }
            }
        }
    }
    ids.into_iter().filter_map(move |id| pools.get(id))
}

#[cfg(test)]
thread_local! {
    static PROBE_CLONES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

// The last path is the only one retained, even during very wide searches.
// Cache references to the original snapshot, never a mutable replay result.
#[derive(Default)]
struct ProbeStart<'a> {
    edges: Vec<Edge>,
    pools: Arc<[&'a Pool]>,
}

struct ProbeScope<'a> {
    pools: &'a BTreeMap<String, Pool>,
    shared: BTreeMap<String, BTreeSet<String>>,
    // Public quote snapshots can be shared across threads. Release the lock
    // before copying any pool or running protocol math.
    last: Mutex<ProbeStart<'a>>,
}

impl<'a> ProbeScope<'a> {
    fn new(pools: &'a BTreeMap<String, Pool>) -> Self {
        Self {
            pools,
            shared: build_shared_index(pools.values()),
            last: Mutex::default(),
        }
    }

    fn candidate(&self, path: &[Edge]) -> BTreeMap<String, Pool> {
        let start = {
            let mut last = self.last.lock().expect("probe scope cache poisoned");
            if last.edges != path {
                last.pools = scoped_pools(self.pools, &self.shared, [path]).collect();
                path.clone_into(&mut last.edges);
            }
            Arc::clone(&last.pools)
        };
        start.iter().map(|&pool| {
            #[cfg(test)]
            PROBE_CLONES.set(PROBE_CLONES.get() + 1);
            (pool.pool_id.clone(), pool.clone())
        }).collect()
    }

    fn replay_in(
        &self,
        blocked: &BTreeMap<String, String>,
        path: &[Edge],
        amount: &Amount,
        hop: &std::cell::Cell<usize>,
        funds: &ProbeFunds<'_>,
    ) -> Result<(Amount, BTreeMap<String, Pool>)> {
        replay_exact_in(
            ReplayPools::Probe(self), blocked, path, amount, funds.funds,
            None, hop, Some(&funds.checks),
        )
    }
}

// Validation and reverse pricing always read the full snapshot. Only the
// forward mutation step needs to distinguish probes from state-returning APIs.
enum ReplayPools<'a, 'bank> {
    Owned(BTreeMap<String, Pool>),
    Borrowed(&'a BTreeMap<String, Pool>),
    Probe(&'a ProbeScope<'bank>),
    #[cfg(test)]
    Reference(&'a BTreeMap<String, Pool>),
}

impl ReplayPools<'_, '_> {
    fn pools(&self) -> &BTreeMap<String, Pool> {
        match self {
            Self::Owned(pools) => pools,
            Self::Borrowed(pools) => pools,
            Self::Probe(scope) => scope.pools,
            #[cfg(test)]
            Self::Reference(pools) => pools,
        }
    }

    fn into_candidate(self, path: &[Edge]) -> BTreeMap<String, Pool> {
        match self {
            Self::Owned(pools) => pools,
            Self::Borrowed(pools) => pools.clone(),
            Self::Probe(scope) => scope.candidate(path),
            #[cfg(test)]
            Self::Reference(pools) => pools.clone(),
        }
    }
}

pub(crate) fn shared_keys(pool: &Pool) -> Vec<String> {
    xone_domain::shared_dependency_keys(pool)
}

pub(crate) fn build_shared_index<'a>(
    pools: impl IntoIterator<Item = &'a Pool>,
) -> BTreeMap<String, BTreeSet<String>> {
    let pools = pools.into_iter().collect::<Vec<_>>();
    let managed_vaults = pools
        .iter()
        .filter_map(|pool| {
            pool.multi_asset
                .as_ref()
                .filter(|state| state.managed_v2.is_some() && !state.vault.is_empty())
                .map(|state| format!("managed:{}:{}", pool.chain_key, state.vault))
        })
        .collect::<BTreeSet<_>>();
    let mut index = BTreeMap::new();
    for pool in pools {
        for key in shared_keys(pool) {
            if key.starts_with("managed:") && !managed_vaults.contains(&key) {
                continue;
            }
            index.entry(key).or_insert_with(BTreeSet::new).insert(pool.pool_id.clone());
        }
    }
    index
}

#[derive(Clone, Default)]
struct PreparedFundChecks {
    meteora_alias: [bool; 2],
    meteora_error: [Option<xone_domain::Error>; 2],
    external_alias: [bool; 2],
}

struct ProbeFunds<'a> {
    funds: Option<Funds<'a>>,
    checks: PreparedFundChecks,
}

impl<'a> ProbeFunds<'a> {
    fn new(pools: &BTreeMap<String, Pool>, funds: Option<Funds<'a>>) -> Self {
        Self { funds, checks: prepared_fund_checks(pools, funds) }
    }

    fn prefix(&self) -> Self {
        // Prefixes return to the sender. Reuse the sender's first full-bank
        // error or alias at both positions without rescanning any accounts.
        Self {
            funds: self.funds.map(|f| Funds { sender: f.sender, recipient: f.sender }),
            checks: PreparedFundChecks {
                meteora_alias: [self.checks.meteora_alias[0]; 2],
                meteora_error: std::array::from_fn(|_| self.checks.meteora_error[0].clone()),
                external_alias: [self.checks.external_alias[0]; 2],
            },
        }
    }
}

fn prepared_fund_checks<'a>(
    pools: &BTreeMap<String, Pool>,
    funds: Option<Funds<'a>>,
) -> PreparedFundChecks {
    let Some(funds) = funds else {
        return PreparedFundChecks::default();
    };
    let addresses = [funds.sender, funds.recipient];
    let mut checks = PreparedFundChecks::default();
    for (index, address) in addresses.into_iter().enumerate() {
        for pool in pools.values() {
            if pool.meteora.is_some() {
                match meteora_internal_accounts(pool) {
                    Ok(accounts) => {
                        if accounts
                            .is_some_and(|accounts| accounts.iter().any(|account| account == address))
                        {
                            checks.meteora_alias[index] = true;
                            break;
                        }
                    }
                    Err(error) => {
                        checks.meteora_error[index] = Some(error);
                        break;
                    }
                }
            }
        }
        checks.external_alias[index] = pools.values().any(|pool| {
            external_fund_accounts(pool)
                .into_iter()
                .any(|account| account.eq_ignore_ascii_case(address))
        });
    }
    checks
}

fn external_fund_accounts(pool: &Pool) -> Vec<&str> {
    let mut accounts = vec![pool.pool_id.as_str()];
    if let Some(state) = &pool.pancake_bsc_lm {
        accounts.extend([
            state.ledger.core.factory.as_str(),
            state.ledger.lm.address.as_str(),
            state.ledger.master_chef.address.as_str(),
        ]);
        accounts.extend(state.predecessors.iter().map(|item| item.address.as_str()));
    }
    if let Some(state) = &pool.pancake_lm {
        accounts.extend([
            state.lm.address.as_str(),
            state.master_chef.address.as_str(),
            state.core.factory.as_str(),
        ]);
    }
    if let Some(state) = &pool.multi_asset {
        accounts.push(state.vault.as_str());
    }
    if let Some(state) = &pool.weighted {
        accounts.push(state.vault.as_str());
    }
    if let Some(state) = &pool.singleton_cl {
        accounts.push(state.manager.as_str());
    }
    if let Some(state) = &pool.singleton_advanced {
        accounts.push(state.snapshot.manager.as_str());
    }
    if let Some(state) = &pool.infinity_bin {
        accounts.extend([state.manager.as_str(), state.vault.as_str()]);
    }
    accounts
}

fn meteora_internal_accounts(pool: &Pool) -> Result<Option<Vec<String>>> {
    pool.meteora
        .as_ref()
        .map(|meteora| meteora.internal_accounts(pool))
        .transpose()
}

impl<'a> ExactInSnapshot<'a> {
    pub fn new(pools: &'a BTreeMap<String, Pool>, funds: Option<Funds<'a>>) -> Result<Self> {
        xone_domain::validate_pool_dependencies(pools.values())?;
        validate_exact_in_funds(has_managed_v2(pools), funds)?;
        Ok(Self {
            blocked: exact_in_unavailable(pools)?,
            scope: ProbeScope::new(pools),
            funds: ProbeFunds::new(pools, funds),
        })
    }

    pub fn quote(&self, edges: &[Edge], input: &Amount) -> Result<Amount> {
        self.scope
            .replay_in(&self.blocked, edges, input, &Default::default(), &self.funds)
            .map(|(amount, _)| amount)
    }
}

fn validate_exact_in_funds(has_managed_v2: bool, funds: Option<Funds<'_>>) -> Result<()> {
    if let (true, Some(funds)) = (has_managed_v2, funds) {
        for address in [funds.sender, funds.recipient] {
            xone_domain::protocols::validate_address(address)?;
            if address == "0x0000000000000000000000000000000000000000" {
                return Err(err("MANAGED_V2_BPT_ZERO_FUNDS_ADDRESS"));
            }
        }
    }
    Ok(())
}

fn exact_in_unavailable(pools: &BTreeMap<String, Pool>) -> Result<BTreeMap<String, String>> {
    let blocked = xone_domain::unavailable_pool_reasons(pools.values())?;
    let mut chain = None;
    for (key, pool) in pools.iter() {
        if key != &pool.pool_id {
            return Err(err("PHYSICAL_POOL_MAP_KEY"));
        }
        if chain.is_some_and(|value| value != &pool.chain_key) {
            return Err(err("CROSS_CHAIN_ROUTE"));
        }
        chain = Some(&pool.chain_key);
    }
    Ok(blocked)
}

fn solana_mixed_estimate_protocol(protocol: &str) -> bool {
    xone_domain::raydium::adapter(protocol).is_some()
        || xone_protocol_math::orca::supports_profile(protocol)
        || xone_protocol_math::raydium_clmm::supports_profile(protocol)
        || xone_domain::meteora::supports_profile(protocol)
        || xone_domain::pump_amm::supports_profile(protocol)
}

fn solana_mixed_estimate_path(path: &[Edge]) -> bool {
    path.len() <= 8
        && path
            .iter()
            .filter(|edge| xone_domain::pump_amm::supports_profile(&edge.protocol))
            .count()
            <= 1
        && path.iter().all(|edge| solana_mixed_estimate_protocol(&edge.protocol))
}

#[allow(clippy::too_many_arguments)]
fn replay_exact_in(
    source: ReplayPools<'_, '_>,
    blocked: &BTreeMap<String, String>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
    trace: Option<&mut ExactInAmountTrace>,
    hop: &std::cell::Cell<usize>,
    prepared_funds: Option<&PreparedFundChecks>,
) -> Result<(Amount, BTreeMap<String, Pool>)> {
    let pools = source.pools();
    if path.is_empty() || input == &Amount::zero() {
        return Err(err("INVALID_PATH"));
    }
    if input.0.bits() > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    validate_orca_two_hop_edges(path)?;
    for edge in path {
        if let Some(reason) = blocked.get(&edge.pool_id) {
            return Err(err(reason));
        }
    }
    if prepared_funds.is_none() && path.iter().any(|edge| {
        pools
            .get(&edge.pool_id)
            .is_some_and(|p| p.meteora.is_some())
    }) {
        if let Some(funds) = funds {
            for address in [funds.sender, funds.recipient] {
                xone_domain::raydium::validate_pubkey(address)?;
                for p in pools.values() {
                    if meteora_internal_accounts(p)?
                        .is_some_and(|accounts| accounts.iter().any(|id| id == address))
                    {
                        return Err(err("METEORA_UNMODELED_SELF_FUNDING"));
                    }
                }
            }
        }
    }
    if prepared_funds.is_some()
        && path
            .iter()
            .any(|edge| pools.get(&edge.pool_id).is_some_and(|p| p.meteora.is_some()))
    {
        if let Some(funds) = funds {
            for (index, address) in [funds.sender, funds.recipient].into_iter().enumerate() {
                xone_domain::raydium::validate_pubkey(address)?;
                if let Some(checks) = prepared_funds {
                    if let Some(error) = &checks.meteora_error[index] {
                        return Err(error.clone());
                    }
                    if checks.meteora_alias[index] {
                        return Err(err("METEORA_UNMODELED_SELF_FUNDING"));
                    }
                }
            }
        }
    }
    if path
        .iter()
        .any(|e| pools.get(&e.pool_id).is_some_and(|p| p.pump.is_some()))
    {
        if path.len() != 1
            && (funds.is_some()
                || !pools
                    .get(&path[0].pool_id)
                    .is_some_and(|pool| pool.chain_key.starts_with("solana:"))
                || !solana_mixed_estimate_path(path))
        {
            return Err(err("PUMP_SINGLE_POOL_TEMPLATE"));
        }
        if let Some(funds) = funds {
            let p = &pools[&path[0].pool_id];
            let m = p.pump.as_ref().ok_or_else(|| err("PUMP_STATE_REQUIRED"))?;
            if funds.sender != m.user || funds.recipient != m.user {
                return Err(err("PUMP_DECLARED_USER_REQUIRED"));
            }
        }
    }
    let contextual = path.iter().any(|edge| {
        pools
            .get(&edge.pool_id)
            .is_some_and(|p| p.slipstream_context.is_some())
    });
    let pancake_contextual = path.iter().any(|edge| {
        pools
            .get(&edge.pool_id)
            .is_some_and(|p| p.pancake_lm.is_some() || p.pancake_bsc_lm.is_some())
    });
    let external_funds_only = pancake_contextual
        || contextual
        || path
            .iter()
            .any(|edge| pools.get(&edge.pool_id).is_some_and(|p| p.lfj.is_some()));
    if external_funds_only {
        if let Some(funds) = funds {
            let error_code = if pancake_contextual {
                "PANCAKE_LM_UNMODELED_SELF_FUNDING"
            } else if contextual {
                "SLIPSTREAM_UNMODELED_SELF_FUNDING"
            } else {
                "LFJ_UNMODELED_SELF_FUNDING"
            };
            for (index, address) in [funds.sender, funds.recipient].into_iter().enumerate() {
                let lower = address.to_ascii_lowercase();
                xone_domain::protocols::validate_address(&lower)?;
                let internal = prepared_funds.map_or_else(
                    || {
                        pools.values().any(|pool| {
                            external_fund_accounts(pool)
                                .into_iter()
                                .any(|owner| owner.eq_ignore_ascii_case(address))
                        })
                    },
                    |checks| checks.external_alias[index],
                );
                if lower == xone_domain::singleton::ZERO_ADDRESS || internal {
                    return Err(err(error_code));
                }
            }
        }
    }
    let mut candidate = source.into_candidate(path);
    let out = evaluate_path_in_place(&mut candidate, path, input, funds, trace, hop)?;
    Ok((out, candidate))
}
fn exact_in_input_token<'a>(pool: &'a Pool, edge: &'a Edge) -> Result<&'a str> {
    if edge.protocol != pool.protocol {
        return Err(err("PATH_PROTOCOL_MISMATCH"));
    }
    if pool.multi_asset.is_some() {
        return edge
            .from_token
            .as_deref()
            .ok_or_else(|| err("MULTI_ASSET_PATH_TOKEN_REQUIRED"));
    }
    if edge.from_token.is_some() {
        return Err(err("LEGACY_PATH_TOKEN_UNEXPECTED"));
    }
    Ok(if edge.zero_for_one {
        &pool.token0
    } else {
        &pool.token1
    })
}

fn evaluate_path_in_place(
    pools: &mut BTreeMap<String, Pool>,
    path: &[Edge],
    input: &Amount,
    funds: Option<Funds<'_>>,
    mut trace: Option<&mut ExactInAmountTrace>,
    progress: &std::cell::Cell<usize>,
) -> Result<Amount> {
    let _math = path_time::start();
    if let Some(funds) = funds {
        validate_funded_trident_path(pools, path, funds)?;
    }
    let mut amount = input.clone();
    let mut previous_output: Option<&str> = None;
    let mut native_second = None;
    for (hop, e) in path.iter().enumerate() {
        progress.set(hop + 1);
        // Keep the input token borrowed from the pre-swap pool through wallet propagation.
        let source_pool = pools.get(&e.pool_id).ok_or_else(|| err("MISSING_POOL"))?.clone();
        let pool = &source_pool;
        if pool.has_pancake_v2_swap() && funds.is_some_and(|f| {
            [f.sender, f.recipient].into_iter().any(|address| {
                [&pool.token0[..], &pool.token1, &pool.pool_id, xone_domain::v2_swap::PANCAKE_FACTORY,
                    xone_domain::singleton::ZERO_ADDRESS]
                    .into_iter().any(|account| account.eq_ignore_ascii_case(address))
            })
        }) {
            return Err(err("EXACT_IN_EXECUTION_ACCOUNT_ALIAS"));
        }
        let solana = pool.chain_key.starts_with("solana:");
        if solana && amount.0.bits() > 64 {
            return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
        }
        let token_in = exact_in_input_token(pool, e)?;
        if previous_output.is_some_and(|t| t != token_in) {
            return Err(err("PATH_TOKEN_CONTINUITY"));
        }
        // Every pair kernel, including context-specific fee/LM branches,
        // produces the pool's opposite token for the selected direction.
        if pool.multi_asset.is_none()
            && &e.to
                != if e.zero_for_one {
                    &pool.token1
                } else {
                    &pool.token0
                }
        {
            return Err(err("PATH_OUTPUT_TOKEN_MISMATCH"));
        }
        let bpt_swap = (pool.protocol == xone_domain::managed_v2_bpt_state::PROTOCOL
            || pool.protocol == xone_domain::managed_v2_circuit_state::PROTOCOL)
            && (token_in == pool.pool_id || e.to == pool.pool_id);
        if !bpt_swap {
            if let (Some(funds), Some(multi)) = (funds, pool.multi_asset.as_ref()) {
                let recipient = if hop + 1 == path.len() {
                    funds.recipient
                } else {
                    funds.sender
                };
                if multi.managed_v2.is_some()
                    && (funds.sender == multi.vault || recipient == multi.vault)
                {
                    // Ordinary swaps currently model external ERC20 movement;
                    // self-funding leaves the actual Vault wallet unchanged.
                    return Err(err("MANAGED_V2_REGULAR_FUNDS_ALIAS_UNSUPPORTED"));
                }
            }
        }
        let q = if let Some(second) = native_second.take() {
            second
        } else if e.orca_two_hop {
            let next = &path[hop + 1];
            let next_pool = pools
                .get(&next.pool_id)
                .ok_or_else(|| err("MISSING_POOL"))?;
            let mut pair = xone_protocol_math::orca_two_hop::quote_exact_in(
                (pool, e.zero_for_one),
                (next_pool, next.zero_for_one),
                &amount,
            )?;
            if pair.intermediate_fee != 0 {
                if let Some(trace) = trace.as_deref_mut() {
                    trace.intermediate_transfer_fees.insert(hop, Amount(pair.intermediate_fee.into()));
                }
            }
            native_second = Some(pair.second);
            pair.first.amount_out = Amount(pair.intermediate_gross.into());
            pair.first
        } else if let Some(state) = &pool.trident_constant_product {
            use xone_protocol_math::trident_constant_product::{quote_exact_in_leg, Settlement};
            let shares_with = |neighbor: Option<&Edge>| {
                neighbor.and_then(|edge| pools.get(&edge.pool_id)).is_some_and(|other| {
                    other.chain_key == pool.chain_key && other.trident_constant_product.as_ref()
                        .is_some_and(|other_state| other_state.bento_box == state.bento_box)
                })
            };
            let settlement = match (
                shares_with(hop.checked_sub(1).and_then(|previous| path.get(previous))),
                shares_with(path.get(hop + 1)),
            ) {
                (false, false) => Settlement::Wallet,
                (false, true) => Settlement::Deposit,
                (true, true) => Settlement::ShareTransfer,
                (true, false) => Settlement::Withdraw,
            };
            quote_exact_in_leg(pool, &amount, e.zero_for_one, settlement)?
        } else if pool.protocol == xone_domain::pancake_bsc_lm::PROFILE {
            xone_protocol_math::pancake_bsc_lm::quote_exact_in(pool, &amount, e.zero_for_one)?
        } else if pool.protocol == xone_domain::pancake_lm::PROFILE {
            xone_protocol_math::pancake_lm::quote_exact_in(pool, &amount, e.zero_for_one)?
        } else if let Some(slipstream) = &pool.slipstream_context {
            let origin = funds.map_or(slipstream.view_origin.as_str(), |funds| funds.sender);
            xone_protocol_math::slipstream_context::quote_exact_in(
                pool,
                &amount,
                e.zero_for_one,
                origin,
            )?
        } else if bpt_swap {
            let funds = funds.ok_or_else(|| err("MANAGED_V2_BPT_FUNDS_REQUIRED"))?;
            let m = pool
                .multi_asset
                .as_ref()
                .and_then(|s| s.managed_v2.as_ref())
                .ok_or_else(|| err("MANAGED_V2_STATE_REQUIRED"))?;
            let (block_number, timestamp) = m
                .execution_context
                .as_ref()
                .map_or((m.block_number, m.timestamp), |c| {
                    (c.block_number, c.timestamp)
                });
            xone_protocol_math::managed_v2_pool::quote_bpt_exact_in_at(
                pool,
                &amount,
                token_in,
                &e.to,
                xone_protocol_math::managed_v2_pool::BptExecution {
                    sender: funds.sender,
                    recipient: if hop + 1 == path.len() {
                        funds.recipient
                    } else {
                        funds.sender
                    },
                    block_number,
                    timestamp,
                },
            )?
        } else if pool.multi_asset.is_some() {
            xone_protocol_math::multi_asset::quote_exact_in_tokens(pool, &amount, token_in, &e.to)?
        } else {
            quote_exact_in(pool, &amount, e.zero_for_one)?
        };
        previous_output = Some(&e.to);
        if q.consumed_in != amount || q.remaining_in != Amount::zero() {
            return Err(err("PARTIAL_FILL_UNSUPPORTED"));
        }
        if q.amount_out == Amount::zero() {
            return Err(err("INSUFFICIENT_OUTPUT"));
        }
        if solana && q.amount_out.0.bits() > 64 {
            return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
        }
        if q.amount_out.0.bits() > 256 {
            return Err(err("AMOUNT_OVERFLOW"));
        }
        shared_vault::propagate(pools, &q.next_pool)?;
        propagate_curve_meta_base(pools, &q.next_pool);
        amount = q.amount_out;
        if let Some(trace) = trace.as_deref_mut() {
            trace.amounts.push(amount.clone());
        }
        propagate_bin_currency(pools, &q.next_pool);
        let hop_funds = funds.map(|f| Funds {
            sender: f.sender,
            recipient: if hop + 1 == path.len() {
                f.recipient
            } else {
                f.sender
            },
        });
        bpt_wallets::propagate(
            pools,
            &q.next_pool,
            token_in,
            &e.to,
            &q.consumed_in,
            &amount,
            hop_funds,
        )?;
        *pools.get_mut(&e.pool_id).ok_or_else(|| err("MISSING_POOL"))? = q.next_pool;
    }
    Ok(amount)
}

pub fn validate_funded_trident_path(
    pools: &BTreeMap<String, Pool>,
    path: &[Edge],
    funds: Funds<'_>,
) -> Result<()> {
    let Some(first) = path
        .iter()
        .find(|edge| edge.protocol == xone_domain::trident::PROFILE)
    else {
        return Ok(());
    };
    let reference = pools
        .get(&first.pool_id)
        .and_then(|pool| pool.trident_constant_product.as_ref())
        .ok_or_else(|| err("TRIDENT_EXECUTION_PATH"))?;
    if path.len() > 8 {
        return Err(err("TRIDENT_EXECUTION_PATH"));
    }
    let mut token_identities = BTreeMap::new();
    for edge in path {
        let pool = pools.get(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
        let state = pool
            .trident_constant_product
            .as_ref()
            .ok_or_else(|| err("TRIDENT_EXECUTION_PATH"))?;
        let contracts = [
            &pool.pool_id,
            &state.factory.address,
            &state.master_deployer.address,
            &state.bento_box.address,
        ];
        if state.factory != reference.factory
            || state.master_deployer != reference.master_deployer
            || state.bento_box != reference.bento_box
            || contracts
                .into_iter()
                .any(|address| address == funds.sender || address == funds.recipient)
        {
            return Err(err("TRIDENT_EXECUTION_PATH"));
        }
        for (address, token) in [&pool.token0, &pool.token1].into_iter().zip(&state.tokens) {
            let identity = (&token.token_code_sha256, token.implementation.as_ref());
            if token_identities.insert(address, identity).is_some_and(|prior| prior != identity) {
                return Err(err("TRIDENT_EXECUTION_PATH"));
            }
        }
    }
    Ok(())
}

pub(crate) fn propagate_curve_meta_base(pools: &mut BTreeMap<String, Pool>, next_pool: &Pool) {
    let Some(meta) = next_pool
        .multi_asset
        .as_ref()
        .and_then(|s| s.curve_meta.as_ref())
    else {
        return;
    };
    let Some(base) = &meta.base_pool_state else {
        return;
    };
    for pool in pools
        .values_mut()
        .filter(|pool| pool.pool_id != next_pool.pool_id)
    {
        let Some(other) = pool
            .multi_asset
            .as_mut()
            .and_then(|s| s.curve_meta.as_mut())
        else {
            continue;
        };
        if other.base_pool == meta.base_pool {
            other.base_virtual_price = meta.base_virtual_price.clone();
            if let Some(other_state) = &mut other.base_pool_state {
                other_state.clone_from(base);
            }
        }
    }
}
pub fn search(
    graph: &Graph,
    pools: &[Pool],
    sell: &str,
    buy: &str,
    input: &Amount,
    budget: Budget,
) -> Result<SearchResult> {
    search_bounded(graph, pools, sell, buy, input, budget, None)
}
pub struct SearchControl<'a> {
    pub cancel: &'a AtomicBool,
    pub deadline: Instant,
}
pub struct SearchExecution<'a> {
    pub max_pools_per_hop: Option<usize>,
    pub control: Option<SearchControl<'a>>,
    pub funds: Option<Funds<'a>>,
}

impl SearchExecution<'_> {
    fn index_pools(&self, pools: &[Pool], chain: &str) -> Result<BTreeMap<String, Pool>> {
        let mut state = BTreeMap::new();
        for pool in pools {
            self.check_budget()?;
            if pool.chain_key != chain {
                return Err(err("CROSS_CHAIN_GRAPH"));
            }
            if state.insert(pool.pool_id.clone(), pool.clone()).is_some() {
                return Err(err("DUPLICATE_PHYSICAL_POOL"));
            }
        }
        Ok(state)
    }

    fn check_budget(&self) -> Result<()> {
        self.check_deadline()?;
        xone_protocol_math::work_budget::check_traversal_budget()
    }

    fn check_deadline(&self) -> Result<()> {
        if self.control.as_ref().is_some_and(|control| {
            control.cancel.load(Ordering::Relaxed) || Instant::now() >= control.deadline
        }) {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        Ok(())
    }
}

// A dead end must not take the only pool slot from a reachable token.
// This checks topology only: a possible path still needs normal amount probes.
struct ContinuationCheck<'a> {
    graph: &'a Graph,
    execution: &'a SearchExecution<'a>,
    excluded: &'a BTreeMap<String, String>,
    target: &'a str,
    reverse: bool,
    remaining: usize,
}

impl ContinuationCheck<'_> {
    fn may_finish(
        &mut self,
        token: &str,
        candidate: &Edge,
        tokens: &[String],
        edges: &[Edge],
        max_hops: usize,
    ) -> Result<bool> {
        if self.execution.max_pools_per_hop.is_none() || token == self.target {
            return Ok(true);
        }
        let hops = max_hops.saturating_sub(edges.len() + 1);
        if hops == 0 {
            return Ok(false);
        }
        let excluded = self.excluded;
        let available = |next: &str, edge: &Edge| {
            next != token
                && !tokens.iter().any(|old| old == next)
                && edge.pool_id != candidate.pool_id
                && !excluded.contains_key(&edge.pool_id)
                && !edges.iter().any(|old| old.pool_id == edge.pool_id)
        };
        // Preserve the indexed last-hop check even if a previous high-degree
        // vertex spent the entire optional lookahead allowance.
        self.walk(token, hops, &available, hops > 1)
    }

    // At most three more hops after the candidate. All extra edge inspections
    // share one allowance per search, independent of priced expansions. If it
    // runs out, the branch is unknown and remains eligible for the pool beam.
    fn walk(
        &mut self,
        token: &str,
        hops: usize,
        available: &dyn Fn(&str, &Edge) -> bool,
        extra: bool,
    ) -> Result<bool> {
        let graph = self.graph;
        let target = self.target;
        let reverse = self.reverse;
        if extra && self.remaining == 0 {
            return Ok(true);
        }
        let (from, to) = if reverse {
            (target, token)
        } else {
            (token, target)
        };
        for edge in graph.edges_between(from, to) {
            self.execution.check_deadline()?;
            if extra {
                if self.remaining == 0 {
                    return Ok(true);
                }
                self.remaining -= 1;
            }
            if available(target, edge) {
                return Ok(true);
            }
        }
        if hops == 1 {
            return Ok(false);
        }
        let mut visit = |next: &str, edge: &Edge| {
            self.execution.check_deadline()?;
            if self.remaining == 0 {
                return Ok(true);
            }
            self.remaining -= 1;
            if next == target || !available(next, edge) {
                return Ok(false);
            }
            self.walk(
                next,
                hops - 1,
                &|other, step| {
                    other != next && step.pool_id != edge.pool_id && available(other, step)
                },
                true,
            )
        };
        if reverse {
            for (next, edge) in graph.incoming_edges(token) {
                if visit(next, edge)? {
                    return Ok(true);
                }
            }
        } else if let Some(edges) = graph.adjacency.get(token) {
            for edge in edges.iter() {
                if visit(&edge.to, edge)? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

pub fn search_bounded(
    graph: &Graph,
    pools: &[Pool],
    sell: &str,
    buy: &str,
    input: &Amount,
    budget: Budget,
    control: Option<SearchControl<'_>>,
) -> Result<SearchResult> {
    search_bounded_with_funds(
        graph,
        pools,
        sell,
        buy,
        input,
        budget,
        SearchExecution {
            max_pools_per_hop: None,
            control,
            funds: None,
        },
    )
}
pub fn search_bounded_with_funds(
    graph: &Graph,
    pools: &[Pool],
    sell: &str,
    buy: &str,
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
) -> Result<SearchResult> {
    search_candidates(
        graph, pools, (sell, buy), input, budget, execution, None, &|_| None, None,
    )
}

#[derive(Clone, Copy)]
pub struct SplitRefinement {
    pub cutoff: Instant,
    pub max_splits: usize,
}

impl From<Instant> for SplitRefinement {
    fn from(cutoff: Instant) -> Self {
        Self {
            cutoff,
            max_splits: usize::MAX,
        }
    }
}

/// Stop optional candidate expansion after a complete input path is available.
pub fn search_with_refinement_cutoff(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<SplitRefinement>,
) -> Result<SearchResult> {
    search_with_refinement_cutoff_and_exclusions(
        graph, pools, endpoints, input, budget, execution, refinement, |_| None,
    )
}

pub fn search_with_refinement_cutoff_and_exclusions(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<SplitRefinement>,
    exclude: impl Fn(&Pool) -> Option<&'static str>,
) -> Result<SearchResult> {
    search_candidates(
        graph,
        pools,
        endpoints,
        input,
        budget,
        execution,
        Some(refinement.into()),
        &exclude,
        None,
    )
}

pub fn search_with_candidate_costs(
    graph: &Graph,
    pools: &[Pool],
    endpoints: (&str, &str),
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: impl Into<SplitRefinement>,
    exclude: impl Fn(&Pool) -> Option<&'static str>,
    costs: &mut CandidateCosts<'_, PathQuote>,
) -> Result<SearchResult> {
    search_candidates(
        graph, pools, endpoints, input, budget, execution, Some(refinement.into()),
        &exclude, Some(costs),
    )
}

// The protocol math enforces the phase ceiling. Search can still consider
// paths that need no tick or bin traversal under its own expansion budget.
pub const CANDIDATE_TRAVERSAL_POLICY: &str = "HALF_REMAINING_STEPS_WITH_OPTIONAL_SPLIT_PROBE_CAP_V3";

#[derive(Default)]
struct SplitRateProbeBudget {
    ceiling: Option<u64>,
    limited: bool,
}

impl SplitRateProbeBudget {
    fn probe<T>(&mut self, quote: impl FnOnce() -> Result<T>) -> Result<T> {
        use xone_protocol_math::work_budget::{traversal_usage, with_traversal_phase};

        let Some(usage) = traversal_usage() else {
            return quote();
        };
        // Once an amount is already verified, reserve work for full quotes
        // on other paths. Optional probes share this ceiling across the search.
        let ceiling = *self.ceiling.get_or_insert_with(|| {
            usage.consumed + usage.limit.saturating_sub(usage.consumed) / 2
        });
        let (result, phase) = with_traversal_phase(ceiling.saturating_sub(usage.consumed), quote);
        self.limited |= phase.is_some_and(|usage| usage.exhausted);
        result
    }
}

#[test]
fn optional_split_probes_leave_work_for_unpriced_paths() {
    use xone_protocol_math::{v3::quote_exact_in, work_budget::with_traversal_budget};

    let pool: Pool =
        serde_json::from_str(include_str!("../../../test/contracts/v3-state.json")).unwrap();
    let amount: Amount = "1000".parse().unwrap();
    let mut rate_budget = SplitRateProbeBudget::default();
    let (full, usage) = with_traversal_budget(3, || {
        quote_exact_in(&pool, &amount, false)?;
        rate_budget.probe(|| quote_exact_in(&pool, &amount, false))?;
        assert_eq!(
            rate_budget
                .probe(|| quote_exact_in(&pool, &amount, false))
                .err()
                .unwrap()
                .0,
            "TRAVERSAL_BUDGET_EXHAUSTED"
        );
        quote_exact_in(&pool, &amount, false)
    })
    .unwrap();
    assert!(full.is_ok());
    assert!(rate_budget.limited);
    assert_eq!(usage.consumed, 3);
    assert!(!usage.exhausted);
}

fn with_candidate_traversal_limit<T>(
    search: impl FnOnce() -> T,
) -> (T, Option<xone_protocol_math::work_budget::TraversalUsage>) {
    use xone_protocol_math::work_budget::{traversal_usage, with_traversal_phase, TraversalUsage};

    let Some(usage) = traversal_usage() else {
        return (search(), None);
    };
    let remaining = usage.limit.saturating_sub(usage.consumed);
    let (result, phase) = with_traversal_phase(remaining / 2, search);
    let phase = phase.map(|phase| TraversalUsage {
        limit: phase.limit.saturating_sub(usage.consumed),
        consumed: phase.consumed.saturating_sub(usage.consumed),
        exhausted: phase.exhausted,
    });
    (result, phase)
}

fn search_candidates(
    graph: &Graph,
    pools: &[Pool],
    (sell, buy): (&str, &str),
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: Option<SplitRefinement>,
    exclude: &dyn Fn(&Pool) -> Option<&'static str>,
    costs: Option<&mut CandidateCosts<'_, PathQuote>>,
) -> Result<SearchResult> {
    let (result, traversal) = crate::with_candidate_traversal_limit(|| {
        search_candidates_inner(
            graph,
            pools,
            (sell, buy),
            input,
            budget,
            execution,
            refinement,
            exclude,
            costs,
        )
    });
    result.map(|mut result| {
        let traversal = result.supplement.main_traversal(traversal);
        result.traversal_limit_hit |= traversal.is_some_and(|phase| phase.exhausted);
        result.traversal = traversal;
        result.budget_exhausted |= result.traversal_limit_hit;
        result
    })
}

fn search_candidates_inner(
    graph: &Graph,
    pools: &[Pool],
    (sell, buy): (&str, &str),
    input: &Amount,
    budget: Budget,
    execution: SearchExecution<'_>,
    refinement: Option<SplitRefinement>,
    exclude: &dyn Fn(&Pool) -> Option<&'static str>,
    costs: Option<&mut CandidateCosts<'_, PathQuote>>,
) -> Result<SearchResult> {
    let funds = execution.funds;
    if graph.chain_key.starts_with("solana:") && input.0.bits() > 64 {
        return Err(err("EXACT_IN_SOLANA_AMOUNT_WIDTH"));
    }
    if input.0.bits() > 256 {
        return Err(err("AMOUNT_OVERFLOW"));
    }
    if sell == buy
        || input == &Amount::zero()
        || !budget.valid()
        || execution.max_pools_per_hop == Some(0)
    {
        return Err(err("INVALID_SEARCH"));
    }
    execution.check_budget()?;
    let base = execution.index_pools(pools, &graph.chain_key)?;
    // Candidate probes always start from this snapshot. Allocation replay can
    // start from modified pools and validates those independently on each call.
    xone_domain::validate_pool_dependencies(base.values())?;
    validate_exact_in_funds(has_managed_v2(&base), funds)?;
    let mut blocked = graph.excluded_pools.clone();
    for (id, reason) in xone_domain::unavailable_pool_reasons(base.values())? {
        blocked.entry(id).or_insert(reason);
    }
    for pool in pools {
        execution.check_deadline()?;
        if let Some(reason) = exclude(pool) {
            blocked.entry(pool.pool_id.clone()).or_insert_with(|| reason.into());
        }
    }
    let failure = deferred::Failure::default();
    let mut misses = deferred::Misses::default();
    let scope = ProbeScope::new(&base);
    let terminal_funds = ProbeFunds::new(&base, funds);
    let prefix_funds = terminal_funds.prefix();
    let probe_path = |path: &[Edge], amount: &Amount, funds: &ProbeFunds<'_>| {
        failure.hop.set(0);
        scope.replay_in(&blocked, path, amount, &failure.hop, funds)
            .inspect_err(|e| failure.observe(e)).map(|(output, _)| output)
    };
    // Apply executor limits to complete routes. Prefixes are scored by their
    // own pool math because their final execution template is still unknown.
    let probe_terminal = |path: &[Edge], amount: &Amount| -> Result<Amount> {
        let signed = funds.is_some() && uses_singleton_signed_execution(path);
        if signed {
            validate_singleton_execution_amount(amount)?;
        }
        let output = probe_path(path, amount, &terminal_funds)?;
        if signed {
            validate_singleton_execution_amount(&output)?;
        }
        Ok(output)
    };
    let can_continue_as_native_pair = |edges: &[Edge], token: &str| {
        can_finish_prefix_as_native_pair(edges)
            && (edges.len() + 1 < budget.max_hops
                || edges.last().is_some_and(|first| {
                    graph.edges_between(token, buy).any(|second| {
                        !blocked.contains_key(&second.pool_id)
                            && edges.iter().all(|edge| edge.pool_id != second.pool_id)
                            && can_quote_orca_pair(&base, first, second)
                    })
                }))
    };
    // A Trident prefix can carry BentoBox shares directly into another pool
    // on the same BentoBox. Keep such a prefix even when standalone scoring
    // tries to withdraw an intermediate token with no liquid balance.
    let can_continue_as_trident_shares = |edges: &[Edge], token: &str| {
        let Some(first) = edges.last() else { return false };
        let Some(first_state) = base
            .get(&first.pool_id)
            .and_then(|pool| pool.trident_constant_product.as_ref())
        else {
            return false;
        };
        first.protocol == xone_domain::trident::PROFILE
            && graph.edges_between(token, buy).any(|second| {
                !blocked.contains_key(&second.pool_id)
                    && edges.iter().all(|edge| edge.pool_id != second.pool_id)
                    && second.protocol == xone_domain::trident::PROFILE
                    && base
                        .get(&second.pool_id)
                        .and_then(|pool| pool.trident_constant_product.as_ref())
                        .is_some_and(|state| {
                            same_trident_bento_box(
                                &state.bento_box.address,
                                &first_state.bento_box.address,
                            )
                        })
            })
    };
    let mut queue = VecDeque::from([PathPrefix {
        tokens: vec![sell.to_owned()],
        edges: Vec::new(),
        score: None,
    }]);
    let mut next_tokens_by_order = Vec::new();
    let mut prefixes = BTreeMap::<String, Vec<PathPrefix>>::new();
    let label_limit = budget.max_candidates.max(4);
    let mut dropped_labels = 0;
    let mut prefix_evaluations = 0;
    let mut prefix_budget_exhausted = false;
    let mut split_rate_budget = SplitRateProbeBudget::default();
    let mut found = Vec::new();
    let mut expansions = 0;
    let mut exhausted = false;
    let mut has_full_path = false;
    let mut refinement_deadline_hit = false;
    let mut signed_limit_hit = false;
    let mut ticks = TickCoverage::default();
    // Split probes can share pool liquidity. Only a proven full order is
    // sufficient to hand off early from search to allocation.
    let cutoff_reached = |has_full_path| {
        has_full_path && refinement.is_some_and(|limits| Instant::now() >= limits.cutoff)
    };
    let mut evaluations = 0;
    let split_parts = if refinement.is_some_and(|limits| limits.max_splits <= 1) {
        1
    } else {
        budget.split_parts
    };
    let mut probes = vec![input.clone()];
    for part in 1..split_parts {
        let amount = Amount::checked(&input.0 * part / split_parts)?;
        if amount != Amount::zero() && !probes.contains(&amount) {
            probes.push(amount);
        }
    }
    let balanced = balanced_split_probes(&probes[1..], input).collect::<Vec<_>>();
    let probe_prefix = |edges: &[Edge],
                        evaluations: usize,
                        prefix_evaluations: &mut usize,
                        has_full_path: bool,
                        split_rate_budget: &mut SplitRateProbeBudget|
     -> Result<PrefixScore> {
        let mut score = PrefixScore::default();
        let mut capacity_limit: Option<&Amount> = None;
        let max_prefix_evaluations = max_prefix_evaluations(budget.max_expansions, evaluations);
        for index in 0..probes.len() {
            // A prefix that cannot carry the whole order is more useful when
            // it can carry a meaningful shard. Try balanced shards first,
            // then fall back to smaller probes if capacity is tight.
            let amount = if index == 0 || score.full_order_output.is_some() {
                &probes[index]
            } else {
                balanced[index - 1]
            };
            execution.check_deadline()?;
            if cutoff_reached(has_full_path) {
                return Err(err(CAPACITY_REFINEMENT_CUTOFF));
            }
            if *prefix_evaluations >= max_prefix_evaluations {
                score.limited = true;
                break;
            }
            *prefix_evaluations += 1;
            let quote = || probe_path(edges, amount, &prefix_funds);
            let result = if score.full_order_output.is_some() {
                split_rate_budget.probe(quote)
            } else {
                quote()
            };
            let output = match result {
                Ok(output) => output,
                Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                    score.limited = true;
                    break;
                }
                Err(error) => {
                    if split_parts > 1 && capacity_limited(&error) {
                        capacity_limit = Some(
                            capacity_limit.map_or(amount, |previous| previous.min(amount)),
                        );
                    }
                    continue;
                }
            };
            if amount == input {
                score.full_order_output = Some(output.clone());
            }
            if score.rate.as_ref().is_none_or(|(out, input)| {
                compare_output_rates((&output, amount), (out, input)).is_lt()
            }) {
                score.rate = Some((output, amount.clone()));
            }
            if amount != input {
                break;
            }
        }
        if let Some(upper) = capacity_limit.filter(|_| score.rate.is_none() && !score.limited) {
            let verified = refine_capacity(&Amount::zero(), upper, |amount| {
                execution.check_deadline()?;
                if cutoff_reached(has_full_path) {
                    return Err(err(CAPACITY_REFINEMENT_CUTOFF));
                }
                if *prefix_evaluations >= max_prefix_evaluations {
                    score.limited = true;
                    return Ok(CapacityProbe::Stop);
                }
                *prefix_evaluations += 1;
                Ok(match split_rate_budget.probe(|| probe_path(edges, amount, &prefix_funds)) {
                    Ok(output) => CapacityProbe::Filled(output),
                    Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                        score.limited = true;
                        CapacityProbe::Stop
                    }
                    Err(error) => capacity_probe_error(&error),
                })
            })?;
            score.rate = verified.map(|(amount, output)| (output, amount));
        }
        Ok(score)
    };
    let mut pool_limit_hit = false;
    let mut continuation_check = ContinuationCheck {
        graph,
        execution: &execution,
        excluded: &blocked,
        target: buy,
        reverse: false,
        remaining: budget.max_expansions,
    };
    'search: while let Some(PathPrefix { tokens, edges, .. }) = queue.pop_front() {
        execution.check_deadline()?;
        let mut continuations = Vec::new();
        let mut terminal_pools = BTreeSet::new();
        let mut full_terminal = false;
        let source = tokens.last().ok_or_else(|| err("INVALID_PATH"))?;
        let neighbors = graph
            .adjacency
            .get(source)
            .into_iter()
            .flat_map(|edges| edges.iter());
        let terminal = graph.edges_between(source, buy);
        let continuation_limit = if edges.len() + 1 < budget.max_hops {
            usize::MAX
        } else {
            0
        };
        let remaining = neighbors
            .filter(|edge| edge.to != buy)
            .take(continuation_limit);
        for e in terminal.chain(remaining) {
            execution.check_deadline()?;
            if blocked.contains_key(&e.pool_id) {
                continue;
            }
            if cutoff_reached(has_full_path) {
                refinement_deadline_hit = true;
                break 'search;
            }
            if expansions >= budget.max_expansions {
                exhausted = true;
                break;
            }
            expansions += 1;
            let pool = base.get(&e.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
            if exact_in_input_token(pool, e)? != source.as_str() {
                return Err(err("EXACT_IN_GRAPH_TOKEN_BINDING"));
            }
            if tokens.contains(&e.to) || edges.iter().any(|p| p.pool_id == e.pool_id) {
                continue;
            }
            if execution.max_pools_per_hop == Some(1)
                && e.to != buy
                && full_terminal
                && !terminal_pools.contains(e.pool_id.as_str())
            {
                pool_limit_hit = true;
                continue;
            }
            if !continuation_check.may_finish(&e.to, e, &tokens, &edges, budget.max_hops)? {
                continue;
            }
            let mut next = edges.clone();
            next.push(e.clone());
            let mut next_tokens = tokens.clone();
            next_tokens.push(e.to.clone());
            let paired = next.len().checked_sub(2).and_then(|first| {
                let used = first > 0 && next[first - 1].orca_two_hop;
                if used || !can_quote_orca_pair(&base, &next[first], &next[first + 1]) {
                    return None;
                }
                let mut paired = next.clone();
                paired[first].orca_two_hop = true;
                Some(paired)
            });
            let mut variants = [Some(next), paired];
            if variants[1].is_some() && orca_uses_token_2022(pool, e.zero_for_one) {
                // The native pair moves the intermediate mint directly
                // between vaults, avoiding the second fee-bearing transfer.
                variants.swap(0, 1);
            }
            for (variant, next) in variants.into_iter().flatten().enumerate() {
                failure.reset();
                if variant > 0 {
                    if expansions >= budget.max_expansions {
                        exhausted = true;
                        break;
                    }
                    expansions += 1;
                }
                if e.to == buy {
                    let mut candidate = None;
                    let mut rate: Option<(Amount, Amount)> = None;
                    let mut capacity_limit: Option<&Amount> = None;
                    for probe_index in 0..probes.len() {
                        let amount = if probe_index == 0 || candidate.is_some() {
                            &probes[probe_index]
                        } else {
                            balanced[probe_index - 1]
                        };
                        execution.check_deadline()?;
                        if cutoff_reached(has_full_path) {
                            refinement_deadline_hit = true;
                            break;
                        }
                        if evaluations + prefix_evaluations >= budget.max_expansions {
                            exhausted = true;
                            break;
                        }
                        evaluations += 1;
                        let quote = || probe_terminal(&next, amount);
                        let result = if candidate.is_some() {
                            split_rate_budget.probe(quote)
                        } else {
                            quote()
                        };
                        if probe_index == 0 {
                            ticks.observe(&result);
                        }
                        match result {
                            Ok(out) => {
                                has_full_path |= amount == input;
                                if rate.as_ref().is_none_or(|(output, input)| {
                                    &out.0 * &input.0 > &output.0 * &amount.0
                                }) {
                                    rate = Some((out.clone(), amount.clone()));
                                }
                                if candidate.is_none() {
                                    candidate = Some(PathQuote {
                                        amount_in: amount.clone(),
                                        edges: next.clone(),
                                        tokens: next_tokens.clone(),
                                        amount_out: out,
                                    });
                                }
                                // Keep a successful full-order quote, but rank it
                                // using a split-size probe as well. Full-order
                                // average prices alone discard useful small pools.
                                if *amount != *input {
                                    if let Some(path) =
                                        candidate.as_mut().filter(|path| path.amount_in != *input)
                                    {
                                        if let Some(upper) = capacity_limit.filter(|&upper| upper > amount) {
                                            let refined = refine_capacity(amount, upper, |probe| {
                                                if evaluations + prefix_evaluations >= budget.max_expansions {
                                                    exhausted = true;
                                                    return Ok(CapacityProbe::Stop);
                                                }
                                                if cutoff_reached(has_full_path) {
                                                    refinement_deadline_hit = true;
                                                    return Ok(CapacityProbe::Stop);
                                                }
                                                execution.check_deadline()?;
                                                evaluations += 1;
                                                Ok(match split_rate_budget.probe(|| probe_terminal(&next, probe)) {
                                                    Ok(output) => CapacityProbe::Filled(output),
                                                    Err(error) => capacity_probe_error(&error),
                                                })
                                            })?;
                                            if let Some((larger, output)) = refined {
                                                if rate.as_ref().is_none_or(|(old_output, old_input)| {
                                                    &output.0 * &old_input.0 > &old_output.0 * &larger.0
                                                }) {
                                                    rate = Some((output.clone(), larger.clone()));
                                                }
                                                path.amount_in = larger;
                                                path.amount_out = output;
                                            }
                                            break;
                                        }
                                        let partial = &probes[1..];
                                        let index = partial.partition_point(|probe| probe <= amount);
                                        if let Some(larger) = partial.get(index) {
                                            if evaluations + prefix_evaluations >= budget.max_expansions {
                                                exhausted = true;
                                                break;
                                            }
                                            if cutoff_reached(has_full_path) {
                                                refinement_deadline_hit = true;
                                                break;
                                            }
                                            execution.check_deadline()?;
                                            evaluations += 1;
                                            if let Ok(output) = probe_terminal(&next, larger) {
                                                if rate.as_ref().is_none_or(|(old_output, old_input)| {
                                                    &output.0 * &old_input.0 > &old_output.0 * &larger.0
                                                }) {
                                                    rate = Some((output.clone(), larger.clone()));
                                                }
                                                path.amount_in = larger.clone();
                                                path.amount_out = output;
                                            }
                                        }
                                    }
                                    break;
                                }
                            }
                            Err(e) => {
                                if e.0 == SINGLETON_EXECUTION_AMOUNT_RANGE {
                                    signed_limit_hit = true;
                                }
                                if split_parts > 1 && capacity_limited(&e) {
                                    capacity_limit = Some(capacity_limit.map_or(amount, |previous| previous.min(amount)));
                                }
                                if !capacity_limited(&e) && ![
                                    "PANCAKE_LM_RAW_BALANCE",
                                    "PANCAKE_LM_FEE_GROWTH_WIDTH",
                                    "PANCAKE_LM_PROTOCOL_MULTIPLICATION_OVERFLOW",
                                    "PANCAKE_LM_REWARD_FULLMATH_WIDTH",
                                    "PANCAKE_LM_REWARD_GROWTH_WIDTH",
                                    "SLIPSTREAM_RAW_BALANCE",
                                    "SLIPSTREAM_FEE_GROWTH_OVERFLOW",
                                    "SLIPSTREAM_REWARD_GROWTH_OVERFLOW",
                                    "LFJ_UINT128_OVERFLOW",
                                    "LFJ_INPUT_UINT128",
                                    "LFJ_PRICE_RANGE",
                                    "LFJ_ORACLE_UINT64_OVERFLOW",
                                    "INFINITY_BIN_INPUT",
                                    "INFINITY_BIN_MAX_LIQUIDITY",
                                    "INFINITY_BIN_APP_RESERVE_UNDERFLOW",
                                    "V2_RESERVE_OVERFLOW",
                                    "V2_SWAP_RESERVE_OVERFLOW",
                                    // Balance-sensitive invariant failures are
                                    // non-monotone. Keep trying the existing
                                    // grid, but never use them as a bisection
                                    // upper bound.
                                    "V2_SWAP_INVARIANT",
                                    "BALANCER_MULTI_MAX_IN_RATIO",
                                    "MANAGED_V2_MAX_IN_RATIO",
                                    "MANAGED_V2_CIRCUIT_BREAKER_TRIPPED",
                                    "MANAGED_V2_BPT_MIN_INVARIANT_RATIO",
                                    "MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH",
                                    "MANAGED_V2_BPT_INSUFFICIENT_BALANCE",
                                    "MANAGED_V2_BPT_VAULT_UINT112",
                                    "WEIGHTED_MAX_IN_RATIO",
                                    "V2_INTERMEDIATE_OVERFLOW",
                                    // Checked Curve arithmetic/packing can exhaust capacity
                                    // for this allocation; every retry revalidates the pool.
                                    "CURVE_UINT256_OVERFLOW",
                                    "CURVE_NG_PACK128_OVERFLOW",
                                    // A smaller shard can fit Orca's amount,
                                    // vault, withholding, or traversal bounds.
                                    "ORCA_U64_AMOUNT",
                                    "ORCA_VAULT_OVERFLOW",
                                    "ORCA_INSUFFICIENT_VAULT",
                                    "TOKEN2022_WITHHELD_OVERFLOW",
                                    "TOKEN2022_VAULT_TOTAL_OVERFLOW",
                                    "RAYCLMM_AMOUNT_WIDTH",
                                    "METEORA_LIQUIDITY_EXHAUSTED",
                                    "METEORA_ARRAY_COVERAGE",
                                    "METEORA_BITMAP_EXTENSION_REQUIRED",
                                    "METEORA_REWARD_BIN_BUDGET",
                                    "METEORA_STEP_BUDGET",
                                    "TRIDENT_BENTO_LIQUIDITY",
                                    "TRIDENT_BENTO_TOTAL_WIDTH",
                                    "TRIDENT_RESERVE_WIDTH",
                                    "INSUFFICIENT_OUTPUT",
                                ]
                                .contains(&e.0.as_str())
                                {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(upper) = capacity_limit.filter(|_| candidate.is_none() && !exhausted && !refinement_deadline_hit) {
                        let found = refine_capacity(&Amount::zero(), upper, |probe| {
                            if evaluations + prefix_evaluations >= budget.max_expansions {
                                exhausted = true;
                                return Ok(CapacityProbe::Stop);
                            }
                            if cutoff_reached(has_full_path) {
                                refinement_deadline_hit = true;
                                return Ok(CapacityProbe::Stop);
                            }
                            execution.check_deadline()?;
                            evaluations += 1;
                            Ok(match split_rate_budget.probe(|| probe_terminal(&next, probe)) {
                                Ok(output) => CapacityProbe::Filled(output),
                                Err(error) => capacity_probe_error(&error),
                            })
                        })?;
                        if let Some((amount, output)) = found {
                            rate = Some((output.clone(), amount.clone()));
                            candidate = Some(PathQuote {
                                amount_in: amount,
                                amount_out: output,
                                edges: next.clone(),
                                tokens: next_tokens.clone(),
                            });
                        }
                    }
                    if let (Some(path), Some((probe_out, probe_in))) = (candidate, rate) {
                        if execution.max_pools_per_hop.is_some() {
                            terminal_pools.insert(e.pool_id.as_str());
                        }
                        full_terminal |= path.amount_in == *input;
                        found.push((path, probe_out, probe_in));
                    } else if split_parts > 1 && !exhausted && !refinement_deadline_hit {
                        misses.record(sell, &next, &failure, &continuation_check);
                    }
                    if exhausted || refinement_deadline_hit {
                        break 'search;
                    }
                } else if next.len() < budget.max_hops {
                    let score = if execution.max_pools_per_hop.is_some() {
                        let score = match probe_prefix(
                            &next, evaluations, &mut prefix_evaluations, has_full_path,
                            &mut split_rate_budget,
                        ) {
                            Err(error) if error.0 == CAPACITY_REFINEMENT_CUTOFF => {
                                refinement_deadline_hit = true;
                                break 'search;
                            }
                            result => result?,
                        };
                        prefix_budget_exhausted |= score.limited;
                        // The next edge can settle an Orca intermediate token
                        // vault-to-vault even when the standalone prefix fails.
                        let can_start_native_two_hop = can_continue_as_native_pair(&next, &e.to);
                        let can_start_trident_shares = can_continue_as_trident_shares(&next, &e.to);
                        if score.rate.is_none()
                            && !score.limited
                            && !can_start_native_two_hop
                            && !can_start_trident_shares
                        {
                            if split_parts > 1 { misses.record(sell, &next, &failure, &continuation_check); }
                            continue;
                        }
                        Some(score)
                    } else {
                        None
                    };
                    continuations.push((
                        e,
                        PathPrefix {
                            tokens: next_tokens.clone(),
                            edges: next,
                            score,
                        },
                    ));
                }
            }
        }
        if exhausted {
            break;
        }
        let retained = execution.max_pools_per_hop.map(|limit| {
            let (retained, limited) = retain_continuation_pools(
                graph,
                continuations.iter().map(|(edge, prefix)| {
                    let score = prefix.score.as_ref();
                    let rate = score.and_then(|score| {
                        score.rate.as_ref().map(|(output, input)| (output, input))
                    });
                    ContinuationProbe {
                        token: &edge.to,
                        stable: diversity::stable(&edge.protocol),
                        pool: &edge.pool_id,
                        full_amount: score.and_then(|score| score.full_order_output.as_ref()),
                        rate,
                        native_only: is_native_only_continuation(
                            rate.is_some(),
                            can_continue_as_native_pair(&prefix.edges, &edge.to),
                            can_continue_as_trident_shares(&prefix.edges, &edge.to),
                        ),
                    }
                }),
                &terminal_pools,
                continuation_slots(limit, terminal_pools.len(), full_terminal),
                false,
            );
            pool_limit_hit |= limited;
            retained
        });
        for (edge, prefix) in continuations {
            if retained
                .as_ref()
                .is_some_and(|pools| !pools.contains(&edge.pool_id))
            {
                continue;
            }
            prefixes
                .entry(edge.to.clone())
                .or_insert_with(|| {
                    next_tokens_by_order.push(edge.to.clone());
                    Vec::new()
                })
                .push(prefix);
        }
        if queue.is_empty() {
            for token in next_tokens_by_order.drain(..) {
                execution.check_deadline()?;
                if cutoff_reached(has_full_path) {
                    refinement_deadline_hit = true;
                    break 'search;
                }
                let labels = prefixes.remove(&token).unwrap_or_default();
                if labels.len() <= 1 {
                    queue.extend(labels);
                    continue;
                }
                let mut scored = Vec::with_capacity(labels.len());
                for mut prefix in labels {
                    let score = match prefix.score.take().map(Ok).unwrap_or_else(|| {
                        probe_prefix(
                            &prefix.edges,
                            evaluations,
                            &mut prefix_evaluations,
                            has_full_path,
                            &mut split_rate_budget,
                        )
                    }) {
                        Err(error) if error.0 == CAPACITY_REFINEMENT_CUTOFF => {
                            refinement_deadline_hit = true;
                            break 'search;
                        }
                        result => result?,
                    };
                    prefix_budget_exhausted |= score.limited;
                    scored.push((prefix, score.rate, score.full_order_output));
                }
                scored.sort_by(|a, b| match (&a.1, &b.1) {
                    (Some((out_a, in_a)), Some((out_b, in_b))) => {
                        compare_output_rates((out_a, in_a), (out_b, in_b))
                    }
                    _ => b.1.is_some().cmp(&a.1.is_some()),
                });
                dropped_labels += scored.len().saturating_sub(label_limit);
                if scored.len() > label_limit {
                    // Leave one slot for the strongest full-size prefix when split probes outrank it.
                    let full_order_index = scored
                        .iter()
                        .enumerate()
                        .filter_map(|(index, (_, _, output))| {
                            output
                                .as_ref()
                                .map(|amount| (amount, std::cmp::Reverse(index)))
                        })
                        .max()
                        .map(|(_, std::cmp::Reverse(index))| index);
                    let mut kept_full_order = full_order_index;
                    if let Some(index) = full_order_index.filter(|&index| index >= label_limit) {
                        scored.swap(label_limit - 1, index);
                        kept_full_order = Some(label_limit - 1);
                    }
                    // A standalone rate cannot rank an unpriced prefix that
                    // can settle through a native pair on the next hop.
                    let needs_native_pair = |index: usize| {
                        let (prefix, rate, _) = &scored[index];
                        rate.is_none() && can_continue_as_native_pair(&prefix.edges, &token)
                    };
                    if !(0..label_limit).any(needs_native_pair) {
                        if let Some(native) = (label_limit..scored.len()).find(|&i| needs_native_pair(i)) {
                            let replace = (0..label_limit)
                                .rev()
                                .find(|&index| Some(index) != kept_full_order);
                            if let Some(index) = replace {
                                scored.swap(index, native);
                            }
                        }
                    }
                    diversity::reserve(
                        graph, &execution, &mut scored, label_limit, None,
                        |i, _| i == 0 || Some(i) == kept_full_order,
                        |row| &row.0.edges, |row| row.1.is_some(),
                    )?;
                }
                queue.extend(
                    scored
                        .into_iter()
                        .take(label_limit)
                        .map(|(prefix, _, _)| prefix),
                );
            }
        }
    }
    execution.check_deadline()?;
    let mut ranking = gas_ranking::Ranking::default();
    if let (Some(costs), Some(limits)) = (costs, refinement) {
        if gas_ranking::would_prune(&found, budget, &execution, false, |p| &p.0.edges)? {
            ranking = gas_ranking::rank(
                found.iter().map(|p| (p.0.amount_in == *input).then_some(&p.0)),
                costs,
                |q| &q.edges,
                |q| &q.amount_out,
                false,
                &execution,
                limits.cutoff,
            )?;
            execution.check_deadline()?;
        }
    }
    pool_limit_hit |= retain_completed_pools(
        graph,
        &mut found,
        &execution,
        false,
        |candidate| &candidate.0.edges,
        |candidate| (candidate.0.amount_in == *input).then_some(&candidate.0),
        |a, b| b.amount_out.cmp(&a.amount_out),
        |a, b| compare_output_rates((&a.1, &a.2), (&b.1, &b.2)),
        &ranking,
    )?;
    let empty_truncated = found.is_empty()
        && (exhausted || pool_limit_hit || prefix_budget_exhausted
            || dropped_labels > 0 || refinement_deadline_hit);
    if found.is_empty() {
        execution.check_budget()?;
        if !empty_truncated && signed_limit_hit {
            return Err(err(SINGLETON_EXECUTION_AMOUNT_RANGE));
        }
    }
    found.sort_by(|a, b| {
        compare_output_rates((&a.1, &a.2), (&b.1, &b.2)).then_with(|| a.0.tokens.cmp(&b.0.tokens))
    });
    retain_unique_ranked_routes(
        &mut found,
        |candidate| &candidate.0.edges,
        |candidate| Some(&candidate.0.amount_in),
    );
    ranking.order_full(&mut found, |candidate| &candidate.0.edges);
    let mut search_work_limit_hit = exhausted || prefix_budget_exhausted;
    let candidate_limit_dropped = found.len().saturating_sub(budget.max_candidates);
    let truncated = candidate_limit_dropped > 0;
    let max_splits = refinement.map_or(usize::MAX, |limits| limits.max_splits);
    let split_enabled = split_parts > 1 && max_splits > 1 && budget.max_candidates > 1;
    let refine_split = split_enabled && found.len() > 1 && refinement.is_some();
    let mut retained_cover = BTreeMap::new();
    if truncated || refine_split {
        // Small-capacity probes may have a better average rate while being
        // unable to fill the order together. Never evict the best already
        // proven full-order fallback solely because of those probe rates.
        let fallback_rank = found
            .iter()
            .enumerate()
            .filter(|(_, p)| p.0.amount_in == *input)
            .max_by(|(_, a), (_, b)| {
                let gross = a.0.amount_out.cmp(&b.0.amount_out);
                if budget.max_candidates == 1 {
                    ranking.compare(&b.0.edges, &a.0.edges).then(gross)
                } else {
                    gross
                }
            })
            .map(|(index, _)| index);
        let fallback = fallback_rank.map(|index| (index, found.remove(index)));
        let remaining = budget.max_candidates - usize::from(fallback.is_some());
        let capacity_cutoff_reached = || {
            (fallback.is_some() || !truncated)
                && refinement.is_some_and(|limits| Instant::now() >= limits.cutoff)
        };
        if split_enabled && capacity_cutoff_reached() {
            refinement_deadline_hit = true;
        } else if split_enabled && (truncated || fallback.is_none()) {
            let mut shortened_probes = BTreeMap::new();
            let mut split_capacity_termination = SplitCapacityTermination::Complete;
            let capacity = prioritize_split_capacity_with_reason(
                &mut found,
                &base,
                (remaining, max_splits),
                input,
                // For input allocations the limit equals the total amount.
                // This reprices a final leg below its recorded probe size.
                fallback.is_none().then_some(input),
                |candidate| {
                    (funds.is_none()
                        || !candidate.0.edges.iter().any(|edge| {
                            edge.protocol == xone_domain::trident::PROFILE
                        }))
                    .then(|| (&candidate.0.amount_in, &candidate.0.amount_in))
                },
                |candidate| &candidate.0.edges,
                |_| false,
                || {
                    execution.check_deadline()?;
                    if capacity_cutoff_reached() {
                        return Err(err(CAPACITY_REFINEMENT_CUTOFF));
                    }
                    Ok(())
                },
                |candidate, amount, _| {
                    let key = (candidate.0.edges.clone(), amount.clone());
                    if let Some(&confirmed) = shortened_probes.get(&key) {
                        return Ok(confirmed);
                    }
                    if evaluations + prefix_evaluations >= budget.max_expansions {
                        search_work_limit_hit = true;
                        return Ok(truncated);
                    }
                    evaluations += 1;
                    let confirmed = match split_rate_budget.probe(|| {
                        probe_terminal(&candidate.0.edges, &Amount(amount.clone()))
                    }) {
                        Ok(output) => !output.0.is_zero(),
                        Err(error) if error.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                            split_rate_budget.limited = true;
                            return Ok(truncated);
                        }
                        Err(error) if error.0 == "BUDGET_EXHAUSTED" => return Err(error),
                        Err(_) => false,
                    };
                    shortened_probes.insert(key, confirmed);
                    Ok(confirmed)
                },
                Some(&mut split_capacity_termination),
            );
            if split_capacity_termination != SplitCapacityTermination::Complete {
                search_work_limit_hit = true;
            }
            match capacity {
                Err(error) if error.0 == CAPACITY_REFINEMENT_CUTOFF => refinement_deadline_hit = true,
                Err(error) => return Err(error),
                Ok(Some(cover)) if cover.len() > 1 => retained_cover = cover,
                Ok(_) => {}
            }
        }
        if split_enabled && !refinement_deadline_hit {
            let (cover, comparisons_limited) = best_disjoint_pair(
                fallback.as_ref().map(|(_, full)| (full.0.edges.as_slice(), &full.0.amount_out)),
                &retained_cover,
                found.iter().map(|candidate| (candidate.0.edges.as_slice(), &candidate.0.amount_in)),
                &base,
                (input, None, split_parts),
                |edges| (funds.is_none() || edges.iter().all(|edge| edge.protocol != xone_domain::trident::PROFILE))
                    .then_some(SplitFamily::General),
                remaining,
                |_| false,
                |total, best| total > best,
                || {
                    execution.check_deadline()?;
                    Ok(!capacity_cutoff_reached())
                },
                |edges, amount| {
                    execution.check_deadline()?;
                    if capacity_cutoff_reached() {
                        refinement_deadline_hit = true;
                        return Ok(None);
                    }
                    if evaluations + prefix_evaluations >= budget.max_expansions {
                        search_work_limit_hit = true;
                        return Ok(None);
                    }
                    evaluations += 1;
                    match split_rate_budget.probe(|| probe_terminal(edges, amount)) {
                        Err(error) if error.0 == "BUDGET_EXHAUSTED" => Err(error),
                        result => Ok(result.ok()),
                    }
                },
            )?;
            search_work_limit_hit |= comparisons_limited;
            refinement_deadline_hit |= capacity_cutoff_reached();
            if let Some(cover) = cover {
                retained_cover = cover;
                if truncated {
                    found.sort_by_key(|candidate| !retained_cover.contains_key(&candidate.0.edges));
                }
            }
        }
        let direct_slot = reserve_direct_fill(
            &mut found,
            remaining,
            fallback.as_ref().map(|(_, full)| full.0.edges.as_slice()),
            &retained_cover,
            |path| &path.0.edges,
            |path| path.0.amount_in == *input,
            |a, b| ranking.compare(&a.0.edges, &b.0.edges)
                .then_with(|| b.0.amount_out.cmp(&a.0.amount_out)),
        );
        let priced_slot = ranking.reserve(&mut found, remaining, &retained_cover, direct_slot, |path| &path.0.edges);
        let available = diversity::reserve(
            graph, &execution, &mut found, remaining,
            fallback.as_ref().map(|(_, full)| full.0.edges.as_slice()),
            |i, path| [direct_slot, priced_slot].contains(&Some(i)) || retained_cover.contains_key(&path.0.edges),
            |path| &path.0.edges, |path| path.0.amount_in == *input,
        )?;
        if split_enabled {
            diversity::reserve_shared(
                &execution, &mut found, remaining, available,
                fallback.as_ref().map(|(_, full)| full.0.edges.as_slice()),
                |path| &path.0.edges, |path| path.0.amount_in == *input,
            )?;
        }
        found.truncate(remaining);
        if let Some((rank, path)) = fallback {
            found.insert(rank.min(found.len()), path);
        }
        exhausted |= truncated;
    }
    execution.check_deadline()?;
    let split_seed = found.iter().enumerate().filter_map(|(index, candidate)| {
        retained_cover.remove(&candidate.0.edges).map(|amount| (index, amount))
    }).collect();
    let priced_seed = ranking.best_retained(found.iter().map(|(path, ..)| {
        (path.amount_in == *input).then_some(path.edges.as_slice())
    }));
    let mut candidates = misses.finish(found.into_iter().map(|p| p.0).collect(), |p| &p.edges,
        &continuation_check, budget, &mut expansions, &mut search_work_limit_hit)?;
    let insufficient_tick_data = ticks.insufficient();
    let supplement = supplement::Request {
        graph, state: &base, excluded: &blocked, execution: &execution,
        start: sell, target: buy, reverse: false, amount: input,
        hops: budget.max_hops, cutoff: refinement.map(|limits| limits.cutoff),
        truncated: search_work_limit_hit
            || pool_limit_hit
            || dropped_labels > 0
            || candidate_limit_dropped > 0
            || refinement_deadline_hit,
    }.append(
        &mut candidates, |q| &q.edges,
        |q| (q.amount_in == *input).then_some(&q.amount_out),
        |edges| Ok(PathQuote {
            amount_out: probe_terminal(edges, input)?,
            amount_in: input.clone(),
            tokens: std::iter::once(sell.to_owned()).chain(edges.iter().map(|e| e.to.clone())).collect(),
            edges: edges.to_vec(),
        }),
    )?;
    if empty_truncated && candidates.is_empty() {
        return Err(err("BUDGET_EXHAUSTED"));
    }
    Ok(SearchResult {
        supplement,
        insufficient_tick_data,
        priced_seed,
        fee_probe_path_limit_hit: ranking.path_limit_hit,
        fee_probe_deadline_hit: ranking.deadline_hit,
        excluded_pools: blocked,
        candidate_limit_dropped,
        search_work_limit_hit,
        pool_limit_hit,
        traversal_limit_hit: split_rate_budget.limited,
        traversal: None,
        candidates,
        split_seed,
        budget_exhausted: exhausted
            || search_work_limit_hit
            || pool_limit_hit
            || dropped_labels > 0
            || refinement_deadline_hit,
        refinement_deadline_hit,
        expansions,
        evaluations,
        prefix_evaluations,
        max_labels_per_token: label_limit,
        dropped_labels,
    })
}

fn max_prefix_evaluations(max_expansions: usize, evaluations: usize) -> usize {
    (max_expansions / 2).min(max_expansions.saturating_sub(evaluations))
}

/// Manager currency balances and protocol counters are shared across physical Bin pools.
/// The caller owns atomic candidate state and commits it after successful full replay.
pub(crate) fn propagate_bin_currency(pools: &mut BTreeMap<String, Pool>, next_pool: &Pool) {
    if let Some(updated) = &next_pool.infinity_bin {
        for other in pools.values_mut() {
            if !other
                .infinity_bin
                .as_ref()
                .is_some_and(|bin| bin.manager == updated.manager)
                || ![&other.token0, &other.token1]
                    .iter()
                    .any(|&t| t == &next_pool.token0 || t == &next_pool.token1)
            {
                continue;
            }
            let other = &mut **other;
            let Some(target) = &mut other.infinity_bin else {
                continue;
            };
            for (token, reserve, fees) in [
                (
                    &next_pool.token0,
                    &updated.app_reserve0,
                    &updated.protocol_fees0,
                ),
                (
                    &next_pool.token1,
                    &updated.app_reserve1,
                    &updated.protocol_fees1,
                ),
            ] {
                if other.token0 == *token {
                    target.app_reserve0 = reserve.clone();
                    target.protocol_fees0 = fees.clone();
                }
                if other.token1 == *token {
                    target.app_reserve1 = reserve.clone();
                    target.protocol_fees1 = fees.clone();
                }
            }
        }
    }
}

#[cfg(test)]
mod supplement_budget_tests {
    use super::max_prefix_evaluations;

    #[test]
    fn primary_prefix_budget_keeps_half_of_the_main_budget() {
        assert_eq!(max_prefix_evaluations(100, 0), 50);
        assert_eq!(max_prefix_evaluations(100, 75), 25);
    }
}

#[cfg(test)]
mod prepared_snapshot_tests {
    use super::*;

    const TRIDENT_A: &str = "0x0000000000000000000000000000000000000001";
    const TRIDENT_B: &str = "0x0000000000000000000000000000000000000002";
    const TRIDENT_C: &str = "0x0000000000000000000000000000000000000003";
    const TRIDENT_D: &str = "0x0000000000000000000000000000000000000004";

    pub(crate) fn pool(id: &str, token0: &str, token1: &str) -> Pool {
        serde_json::from_value(serde_json::json!({
            "chain_key": "evm:31337", "pool_id": id, "protocol": "uniswap-v2",
            "token0": token0, "token1": token1, "reserve0": "1000000", "reserve1": "1000000",
            "fee_numerator": 3, "fee_denominator": 1000,
            "adapter_version": "uniswap-v2/1", "token_behavior": "standard"
        })).unwrap()
    }

    pub(crate) fn trident_pool(id: u32, token0: &str, token1: &str) -> Pool {
        let address = |value: u32| format!("0x{value:040x}");
        let token_state = |token: &str| {
            let code = token.trim_start_matches("0x");
            serde_json::json!({
                "token_code_sha256": format!("{code:0>64}"),
                "reserve_shares": "1000000",
                "balance_shares": "1000000",
                "elastic": "6000000",
                "base": "3000000",
                "liquid_balance": "3000000",
                "price_cumulative_last": "0"
            })
        };
        serde_json::from_value(serde_json::json!({
            "chain_key": "evm:31337",
            "pool_id": address(id),
            "protocol": xone_domain::trident::PROFILE,
            "adapter_version": xone_domain::trident::ADAPTER,
            "token0": token0,
            "token1": token1,
            "reserve0": "0",
            "reserve1": "0",
            "fee_numerator": 30,
            "fee_denominator": 10000,
            "token_behavior": "standard",
            "trident_constant_product": {
                "pool_code_sha256": format!("{id:064x}"),
                "factory": {
                    "address": address(100),
                    "code_sha256": format!("{:064x}", 100)
                },
                "master_deployer": {
                    "address": address(101),
                    "code_sha256": format!("{:064x}", 101)
                },
                "bento_box": {
                    "address": address(102),
                    "code_sha256": format!("{:064x}", 102)
                },
                "tokens": [token_state(token0), token_state(token1)],
                "fee": 30,
                "twap": false,
                "block_timestamp_last": 0,
                "block_hash": format!("0x{:064x}", 103),
                "timestamp_ms": 1000
            }
        }))
        .unwrap()
    }

    #[test]
    fn prepared_scope_tracks_route_pools_and_ignores_unrelated_rows() {
        let mut bank = BTreeMap::new();
        for index in 0..3000 {
            let id = format!("0x{:040x}", index + 1);
            let a = format!("0x{:040x}", index + 10_000);
            let b = format!("0x{:040x}", index + 20_000);
            bank.insert(id.clone(), pool(&id, &a, &b));
        }
        let route_pool = pool("0x0000000000000000000000000000000000009999", "A", "B");
        bank.insert(route_pool.pool_id.clone(), route_pool.clone());
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: "uniswap-v2".into(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: "B".into(),
        };
        assert_eq!(prepared.scope_for_paths([std::slice::from_ref(&edge)]).len(), 1);
        let prepared_out = exact_out::PreparedExactOutSnapshot::new(&bank, None).unwrap();
        assert_eq!(prepared_out.scope_for_paths([std::slice::from_ref(&edge)]).len(), 1);
    }

    #[test]
    fn prepared_scope_includes_shared_infinity_bin_neighbour() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/infinity-bin-pools.json"
        ))
        .unwrap();
        let pools = fixture["banks"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
            .collect::<Vec<_>>();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: pools[0].protocol.clone(),
            pool_id: pools[0].pool_id.clone(),
            zero_for_one: true,
            to: pools[0].token1.clone(),
        };
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scope = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
        assert_eq!(scope.len(), 2);
        assert!(scope.contains_key(&pools[1].pool_id));
    }

    #[test]
    fn prepared_scope_includes_all_shared_trident_tokens_and_validates_an_unrouted_neighbour() {
        let first = trident_pool(10, TRIDENT_A, TRIDENT_B);
        let second = trident_pool(11, TRIDENT_B, TRIDENT_C);
        let neighbour = trident_pool(12, TRIDENT_B, TRIDENT_D);
        let bank = [first.clone(), second.clone(), neighbour.clone()]
            .into_iter()
            .map(|pool| (pool.pool_id.clone(), pool))
            .collect::<BTreeMap<_, _>>();
        let edge = |pool: &Pool, zero_for_one: bool| Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(),
            zero_for_one,
            to: if zero_for_one {
                pool.token1.clone()
            } else {
                pool.token0.clone()
            },
        };
        let first_edge = edge(&first, true);
        let second_edge = edge(&second, true);
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scope = prepared.scope_for_paths([
            std::slice::from_ref(&first_edge),
            std::slice::from_ref(&second_edge),
        ]);
        assert_eq!(scope.len(), 3);
        let (_, mut state) = prepared
            .replay_owned(
                scope,
                std::slice::from_ref(&first_edge),
                &"100".parse().unwrap(),
                None,
                None,
            )
            .unwrap();
        state
            .get_mut(&neighbour.pool_id)
            .unwrap()
            .trident_constant_product
            .as_mut()
            .unwrap()
            .tokens[0]
            .base
            .0 += 1u8;
        let error = prepared
            .replay_owned(
                state,
                std::slice::from_ref(&second_edge),
                &"100".parse().unwrap(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "TRIDENT_BENTO_TOKEN_DEPENDENCY");
    }

    #[test]
    fn prepared_scope_includes_managed_vault_neighbour_and_validates_wallet_state() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/managed-v2-shared-vault.json"
        ))
        .unwrap();
        let pools = fixture["banks"]["H38"]["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
            .collect::<Vec<_>>();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let edge = |pool: &Pool| Edge {
            orca_two_hop: false,
            from_token: Some(pool.token0.clone()),
            protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(),
            zero_for_one: true,
            to: pool.token1.clone(),
        };
        let first = edge(&pools[0]);
        let second = edge(&pools[1]);
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scope = prepared.scope_for_paths([std::slice::from_ref(&first)]);
        assert_eq!(scope.len(), pools.len());
        let (_, mut state) = prepared
            .replay_owned(
                scope,
                std::slice::from_ref(&first),
                &"100000000000000000000".parse().unwrap(),
                None,
                None,
            )
            .unwrap();
        state
            .get_mut(&second.pool_id)
            .unwrap()
            .multi_asset
            .as_mut()
            .unwrap()
            .managed_v2
            .as_mut()
            .unwrap()
            .token_info[0]
            .vault_actual_balance
            .0 += 1u8;
        let error = prepared
            .replay_owned(
                state,
                std::slice::from_ref(&second),
                &"100000000000000000000".parse().unwrap(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "SHARED_VAULT_WALLET");
    }

    #[test]
    fn prepared_scope_includes_all_curve_meta_base_neighbours_and_validates_one_outside_route() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/curve-meta-service.json"
        ))
        .unwrap();
        let pools = [0usize, 8, 16, 24]
            .into_iter()
            .map(|index| {
                serde_json::from_value::<Pool>(fixture["cases"][index]["pool"].clone()).unwrap()
            })
            .collect::<Vec<_>>();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let edge = |pool: &Pool| Edge {
            orca_two_hop: false,
            from_token: Some(pool.token0.clone()),
            protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(),
            zero_for_one: true,
            to: pool.token1.clone(),
        };
        let first = edge(&pools[0]);
        let second = edge(&pools[1]);
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scope = prepared.scope_for_paths([std::slice::from_ref(&first)]);
        assert_eq!(scope.len(), pools.len());
        let (_, mut state) = prepared
            .replay_owned(
                scope,
                std::slice::from_ref(&first),
                &"1".parse().unwrap(),
                None,
                None,
            )
            .unwrap();
        state
            .get_mut(&pools[2].pool_id)
            .unwrap()
            .multi_asset
            .as_mut()
            .unwrap()
            .curve_meta
            .as_mut()
            .unwrap()
            .base_virtual_price
            .0 += 1u8;
        let error = prepared
            .replay_owned(
                state,
                std::slice::from_ref(&second),
                &"1".parse().unwrap(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "CURVE_META_DEPENDENCY_CONFLICT");
    }

    #[test]
    fn prepared_scope_indexes_pump_shared_accounts() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/pump-amm-execution-bank.json"
        ))
        .unwrap();
        let pools = fixture["cases"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|case| case.get("pool"))
            .map(|pool| serde_json::from_value::<Pool>(pool.clone()).unwrap())
            .map(|pool| (pool.pool_id.clone(), pool))
            .collect::<BTreeMap<_, _>>()
            .into_values()
            .collect::<Vec<_>>();
        assert_eq!(pools.len(), 2);
        let first = pools[0].clone();
        let second = pools[1].clone();
        let mut aligned_second = second.clone();
        for account in &first.pump.as_ref().unwrap().accounts {
            if let Some(other) = aligned_second
                .pump
                .as_mut()
                .unwrap()
                .accounts
                .iter_mut()
                .find(|other| other.address == account.address)
            {
                *other = account.clone();
            }
        }
        let bank = BTreeMap::from([
            (first.pool_id.clone(), first.clone()),
            (aligned_second.pool_id.clone(), aligned_second),
        ]);
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: first.protocol.clone(),
            pool_id: first.pool_id.clone(),
            zero_for_one: true,
            to: first.token1.clone(),
        };
        let index = PreparedScopeIndex::new(bank);
        let scope = index.scope_for_paths([std::slice::from_ref(&edge)]);
        assert_eq!(scope.len(), 2);
        let shared_address = first
            .pump
            .as_ref()
            .unwrap()
            .accounts
            .iter()
            .find(|account| {
                second
                    .pump
                    .as_ref()
                    .unwrap()
                    .accounts
                    .iter()
                    .any(|other| other.address == account.address)
            })
            .unwrap()
            .address
            .clone();
        let mut changed = scope;
        changed
            .get_mut(&second.pool_id)
            .unwrap()
            .pump
            .as_mut()
            .unwrap()
            .account_mut(&shared_address)
            .unwrap()
            .lamports += 1;
        let error = xone_domain::validate_pool_dependencies(changed.values()).unwrap_err();
        assert_eq!(error.0, "PUMP_SHARED_ACCOUNT_CONFLICT");
    }

    #[test]
    fn prepared_scope_uses_actual_bpt_edge_tokens() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/managed-v2-bpt-pools.json"
        ))
        .unwrap();
        let mut managed = fixture["banks"][0]["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
            .collect::<Vec<_>>();
        let ordinary = managed[1].clone();
        managed[0]
            .multi_asset
            .as_mut()
            .unwrap()
            .vault = "0x00000000000000000000000000000000000000aa".into();
        let mut bank = BTreeMap::from([(ordinary.pool_id.clone(), ordinary.clone())]);
        bank.insert(managed[0].pool_id.clone(), managed[0].clone());
        let edge = Edge {
            orca_two_hop: false,
            from_token: Some(managed[0].pool_id.clone()),
            protocol: ordinary.protocol.clone(),
            pool_id: ordinary.pool_id.clone(),
            zero_for_one: true,
            to: ordinary.token1.clone(),
        };
        let index = PreparedScopeIndex::new(bank);
        let scope = index.scope_for_paths([std::slice::from_ref(&edge)]);
        assert!(scope.contains_key(&ordinary.pool_id));
        assert!(scope.contains_key(&managed[0].pool_id));
    }

    #[test]
    fn prepared_replay_rejects_an_ordinary_pool_route_through_bpt_without_funds() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/managed-v2-bpt-pools.json"
        ))
        .unwrap();
        let managed = fixture["banks"][0]["pools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
            .collect::<Vec<_>>();
        let ordinary = pool(
            "0x0000000000000000000000000000000000000001",
            "0x0000000000000000000000000000000000000002",
            &managed[0].pool_id,
        );
        let bank = BTreeMap::from([
            (ordinary.pool_id.clone(), ordinary.clone()),
            (managed[0].pool_id.clone(), managed[0].clone()),
        ]);
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: ordinary.protocol.clone(),
            pool_id: ordinary.pool_id.clone(),
            zero_for_one: true,
            to: managed[0].pool_id.clone(),
        };
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let error = prepared
            .replay_owned(
                prepared.scope_for_paths([std::slice::from_ref(&edge)]),
                std::slice::from_ref(&edge),
                &"100".parse().unwrap(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "MANAGED_V2_BPT_FUNDS_REQUIRED");
    }

    #[test]
    fn prepared_replay_validates_shared_state_before_the_next_leg() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/infinity-bin-pools.json"
        ))
        .unwrap();
        let pools = fixture["banks"][0]["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| serde_json::from_value::<Pool>(item["pool"].clone()).unwrap())
            .collect::<Vec<_>>();
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let edge_for = |trade: &serde_json::Value| {
            let pool = pools
                .iter()
                .find(|pool| {
                    pool.infinity_bin
                        .as_ref()
                        .is_some_and(|state| state.pool_id == trade["pool_id"])
                })
                .unwrap();
            let zero_for_one = trade["zero_for_one"].as_bool().unwrap();
            Edge {
                orca_two_hop: false,
                from_token: None,
                protocol: pool.protocol.clone(),
                pool_id: pool.pool_id.clone(),
                zero_for_one,
                to: if zero_for_one {
                    pool.token1.clone()
                } else {
                    pool.token0.clone()
                },
            }
        };
        let first_trade = &fixture["trades"][0];
        let second_trade = &fixture["trades"][2];
        let first = edge_for(first_trade);
        let second = edge_for(second_trade);
        let first_amount: Amount = first_trade["amount_in"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let second_amount: Amount = second_trade["amount_in"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scoped = prepared.scope_for_paths([
            std::slice::from_ref(&first),
            std::slice::from_ref(&second),
        ]);
        let (_, mut state) = prepared
            .replay_owned(
                scoped,
                std::slice::from_ref(&first),
                &first_amount,
                None,
                None,
            )
            .unwrap();
        state
            .get_mut(&second.pool_id)
            .unwrap()
            .infinity_bin
            .as_mut()
            .unwrap()
            .protocol_fees0 = Amount::zero();
        let error = prepared
            .replay_owned(
                state,
                std::slice::from_ref(&second),
                &second_amount,
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "INFINITY_BIN_CURRENCY_DEPENDENCY_CONFLICT");
    }

    #[test]
    fn prepared_exact_out_replay_validates_shared_state_before_the_next_leg() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/infinity-bin-exact-out.json"
        ))
        .unwrap();
        let pools: Vec<Pool> = serde_json::from_value(fixture["grids"][0]["pools"].clone())
            .unwrap();
        let zero_for_one = fixture["grids"][0]["zeroForOne"].as_bool().unwrap();
        let edge_for = |pool: &Pool| Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: pool.protocol.clone(),
            pool_id: pool.pool_id.clone(),
            zero_for_one,
            to: if zero_for_one {
                pool.token1.clone()
            } else {
                pool.token0.clone()
            },
        };
        let first = edge_for(&pools[0]);
        let second = edge_for(&pools[1]);
        let target: Amount = "1000".parse().unwrap();
        let funds = Funds {
            sender: "0x000000000000000000000000000000000000dead",
            recipient: "0x000000000000000000000000000000000000beef",
        };
        let bank = pools
            .iter()
            .map(|pool| (pool.pool_id.clone(), pool.clone()))
            .collect::<BTreeMap<_, _>>();
        let prepared = exact_out::PreparedExactOutSnapshot::new(&bank, Some(funds)).unwrap();
        let scoped = prepared.scope_for_paths([
            std::slice::from_ref(&first),
            std::slice::from_ref(&second),
        ]);
        let (_, mut state) = prepared
            .replay_owned(scoped, std::slice::from_ref(&first), &target, Some(funds))
            .unwrap();
        state
            .get_mut(&second.pool_id)
            .unwrap()
            .infinity_bin
            .as_mut()
            .unwrap()
            .protocol_fees0 = Amount::zero();
        let error = prepared
            .replay_owned(state, std::slice::from_ref(&second), &target, Some(funds))
            .unwrap_err();
        assert_eq!(error.0, "INFINITY_BIN_CURRENCY_DEPENDENCY_CONFLICT");
    }

    #[test]
    fn prepared_exact_in_replay_matches_public_replay() {
        let route_pool = pool("0x0000000000000000000000000000000000009999", "A", "B");
        let mut bank = BTreeMap::new();
        bank.insert(route_pool.pool_id.clone(), route_pool.clone());
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: "uniswap-v2".into(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: "B".into(),
        };
        let input: Amount = "100".parse().unwrap();
        let (public_out, _) = evaluate_path_owned(bank.clone(), std::slice::from_ref(&edge), &input, None).unwrap();
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let scoped = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
        let (prepared_out, _) = prepared
            .replay_owned(scoped, std::slice::from_ref(&edge), &input, None, None)
            .unwrap();
        assert_eq!(prepared_out, public_out);
    }

    #[test]
    fn prepared_exact_out_replay_matches_public_replay() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let route_pool: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone()).unwrap();
        let mut bank = BTreeMap::new();
        bank.insert(route_pool.pool_id.clone(), route_pool.clone());
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: route_pool.protocol.clone(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: route_pool.token1.clone(),
        };
        let target: Amount = "1".parse().unwrap();
        let (public_quote, _) = exact_out::evaluate_path_owned(
            bank.clone(),
            std::slice::from_ref(&edge),
            &target,
            None,
        )
        .unwrap();
        let prepared = exact_out::PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let scoped = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
        let (prepared_quote, _) = prepared
            .replay_owned(scoped, std::slice::from_ref(&edge), &target, None)
            .unwrap();
        assert_eq!(prepared_quote.edges, public_quote.edges);
        assert_eq!(prepared_quote.tokens, public_quote.tokens);
        assert_eq!(prepared_quote.amounts, public_quote.amounts);
        assert_eq!(prepared_quote.amount_in, public_quote.amount_in);
        assert_eq!(prepared_quote.amount_out, public_quote.amount_out);
        assert_eq!(prepared_quote.target_output, public_quote.target_output);
        assert_eq!(prepared_quote.factory, public_quote.factory);
    }

    #[test]
    fn prepared_exact_out_replay_preserves_full_snapshot_unavailable_reasons() {
        let mut route_pool = pool(
            "0x0000000000000000000000000000000000000001",
            "A",
            "B",
        );
        route_pool.token_behavior = "fee-on-transfer".into();
        let bank = BTreeMap::from([(route_pool.pool_id.clone(), route_pool.clone())]);
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: route_pool.protocol.clone(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: route_pool.token1.clone(),
        };
        let prepared = exact_out::PreparedExactOutSnapshot::new(&bank, None).unwrap();
        let mut state = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
        state
            .get_mut(&route_pool.pool_id)
            .unwrap()
            .token_behavior = "standard".into();
        let error = prepared
            .replay_owned(state, std::slice::from_ref(&edge), &"1".parse().unwrap(), None)
            .unwrap_err();
        assert_eq!(error.0, "TOKEN_BEHAVIOR_UNSUPPORTED");
    }

    #[test]
    fn managed_key_is_not_indexed_without_a_managed_pool() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/managed-v2-bpt-pools.json"
        ))
        .unwrap();
        let mut ordinary: Pool = serde_json::from_value(
            fixture["banks"][0]["pools"][0]["pool"].clone(),
        )
        .unwrap();
        ordinary.multi_asset.as_mut().unwrap().managed_v2 = None;
        let managed_key = shared_keys(&ordinary)
            .into_iter()
            .find(|key| key.starts_with("managed:"))
            .unwrap();
        let index = build_shared_index(std::iter::once(&ordinary));
        assert!(!index.contains_key(&managed_key));
    }

    #[test]
    fn prepared_exact_in_fund_scan_includes_an_unrelated_pancake_pool() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/pancake-lm-state.json"
        ))
        .unwrap();
        let route_pool: Pool = serde_json::from_value(fixture["cases"][0]["pool"].clone())
            .unwrap();
        let unrelated = pool(
            "0x1111111111111111111111111111111111111111",
            "A",
            "B",
        );
        let bank = BTreeMap::from([
            (route_pool.pool_id.clone(), route_pool.clone()),
            (unrelated.pool_id.clone(), unrelated),
        ]);
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: route_pool.protocol.clone(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: route_pool.token1.clone(),
        };
        let funds = Funds {
            sender: "0x1111111111111111111111111111111111111111",
            recipient: "0x2222222222222222222222222222222222222222",
        };
        let prepared = PreparedExactInSnapshot::new(&bank, Some(funds)).unwrap();
        let amount: Amount = "1".parse().unwrap();
        let error = prepared
            .replay_owned(
                prepared.scope_for_paths([std::slice::from_ref(&edge)]),
                std::slice::from_ref(&edge),
                &amount,
                Some(funds),
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "PANCAKE_LM_UNMODELED_SELF_FUNDING");
    }

    #[test]
    fn prepared_fund_checks_keep_unrouted_meteora_errors_deferred() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/meteora-execution-bank.json"
        ))
        .unwrap();
        let mut unrelated: Pool = serde_json::from_value(fixture["pool"].clone()).unwrap();
        unrelated
            .meteora
            .as_mut()
            .unwrap()
            .pair_data = "00".into();
        let funds = Funds {
            sender: "0x1111111111111111111111111111111111111111",
            recipient: "0x2222222222222222222222222222222222222222",
        };
        let bank = BTreeMap::from([(unrelated.pool_id.clone(), unrelated)]);
        let checks = prepared_fund_checks(&bank, Some(funds));
        assert!(checks.meteora_error.iter().any(Option::is_some));
    }

    #[test]
    fn prepared_exact_in_fund_scan_covers_slipstream_and_lfj_accounts() {
        let assert_rejected = |route_pool: Pool, error_code: &str| {
            let unrelated = pool(
                "0x1111111111111111111111111111111111111111",
                "A",
                "B",
            );
            let bank = BTreeMap::from([
                (route_pool.pool_id.clone(), route_pool.clone()),
                (unrelated.pool_id.clone(), unrelated),
            ]);
            let edge = Edge {
                orca_two_hop: false,
                from_token: None,
                protocol: route_pool.protocol.clone(),
                pool_id: route_pool.pool_id.clone(),
                zero_for_one: true,
                to: route_pool.token1.clone(),
            };
            let funds = Funds {
                sender: "0x1111111111111111111111111111111111111111",
                recipient: "0x2222222222222222222222222222222222222222",
            };
            let prepared = PreparedExactInSnapshot::new(&bank, Some(funds)).unwrap();
            let error = prepared
                .replay_owned(
                    prepared.scope_for_paths([std::slice::from_ref(&edge)]),
                    std::slice::from_ref(&edge),
                    &"1".parse().unwrap(),
                    Some(funds),
                    None,
                )
                .unwrap_err();
            assert_eq!(error.0, error_code);
        };

        let assert_factory_matches_public = |route_pool: Pool, factory: &str| {
            let bank = BTreeMap::from([(route_pool.pool_id.clone(), route_pool.clone())]);
            let edge = Edge {
                orca_two_hop: false,
                from_token: None,
                protocol: route_pool.protocol.clone(),
                pool_id: route_pool.pool_id.clone(),
                zero_for_one: true,
                to: route_pool.token1.clone(),
            };
            let funds = Funds {
                sender: factory,
                recipient: "0x2222222222222222222222222222222222222222",
            };
            let public = evaluate_path_owned(
                bank.clone(),
                std::slice::from_ref(&edge),
                &"1".parse().unwrap(),
                Some(funds),
            );
            let prepared = PreparedExactInSnapshot::new(&bank, Some(funds)).unwrap();
            let scoped = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
            let prepared = prepared.replay_owned(
                scoped,
                std::slice::from_ref(&edge),
                &"1".parse().unwrap(),
                Some(funds),
                None,
            );
            assert_eq!(
                public.as_ref().map(|(amount, _)| amount),
                prepared.as_ref().map(|(amount, _)| amount),
            );
            assert_eq!(
                public.as_ref().map_err(|error| error.0.clone()),
                prepared.as_ref().map_err(|error| error.0.clone()),
            );
        };

        let slipstream: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/slipstream-context-state.json"
        ))
        .unwrap();
        assert_rejected(
            serde_json::from_value(slipstream["cases"][0]["pool"].clone()).unwrap(),
            "SLIPSTREAM_UNMODELED_SELF_FUNDING",
        );
        let slipstream_pool: Pool =
            serde_json::from_value(slipstream["cases"][0]["pool"].clone()).unwrap();
        let slipstream_factory = slipstream_pool
            .slipstream_context
            .as_ref()
            .unwrap()
            .core
            .factory
            .clone();
        assert_factory_matches_public(slipstream_pool, &slipstream_factory);

        let lfj: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/lfj-v21-state.json"
        ))
        .unwrap();
        assert_rejected(
            serde_json::from_value(lfj["cases"][0]["pool"].clone()).unwrap(),
            "LFJ_UNMODELED_SELF_FUNDING",
        );
        let lfj_pool: Pool = serde_json::from_value(lfj["cases"][0]["pool"].clone()).unwrap();
        let lfj_factory = lfj_pool.lfj.as_ref().unwrap().factory.clone();
        assert_factory_matches_public(lfj_pool, &lfj_factory);
    }

    #[test]
    fn prepared_replay_preserves_full_snapshot_unavailable_reasons() {
        let mut route_pool = pool(
            "0x0000000000000000000000000000000000000001",
            "A",
            "B",
        );
        route_pool.token_behavior = "fee-on-transfer".into();
        let bank = BTreeMap::from([(route_pool.pool_id.clone(), route_pool.clone())]);
        let edge = Edge {
            orca_two_hop: false,
            from_token: None,
            protocol: route_pool.protocol.clone(),
            pool_id: route_pool.pool_id.clone(),
            zero_for_one: true,
            to: route_pool.token1.clone(),
        };
        let prepared = PreparedExactInSnapshot::new(&bank, None).unwrap();
        let mut state = prepared.scope_for_paths([std::slice::from_ref(&edge)]);
        state
            .get_mut(&route_pool.pool_id)
            .unwrap()
            .token_behavior = "standard".into();
        let error = prepared
            .replay_owned(
                state,
                std::slice::from_ref(&edge),
                &"100".parse().unwrap(),
                None,
                None,
            )
            .unwrap_err();
        assert_eq!(error.0, "TOKEN_BEHAVIOR_UNSUPPORTED");
    }

    #[test]
    fn prepared_exact_out_validate_funds_scans_an_unrelated_pool() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test/contracts/v2-exact-out.json"
        ))
        .unwrap();
        let route_pool: Pool = serde_json::from_value(fixture["cases"][0]["pools"][0].clone())
            .unwrap();
        let unrelated = pool(
            "0x1111111111111111111111111111111111111111",
            "A",
            "B",
        );
        let bank = BTreeMap::from([
            (route_pool.pool_id.clone(), route_pool),
            (unrelated.pool_id.clone(), unrelated),
        ]);
        let funds = Funds {
            sender: "0x1111111111111111111111111111111111111111",
            recipient: "0x2222222222222222222222222222222222222222",
        };
        let error = match exact_out::PreparedExactOutSnapshot::new(&bank, Some(funds)) {
            Err(error) => error,
            Ok(_) => panic!("prepared exact-out funds check unexpectedly succeeded"),
        };
        assert_eq!(error.0, "EXACT_OUT_UNMODELED_SELF_FUNDING");
    }

}
