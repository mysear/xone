use crate::{missing_ticks, Budget, ContinuationCheck, Edge};
use std::{cell::Cell, collections::{BTreeMap, BTreeSet}, ops::{Deref, DerefMut}};
use xone_domain::Result;

const MAX_FAILURES: usize = 64;
const MAX_DEFERRED: usize = 8;
const MAX_PREDECESSORS: usize = 4;

/// Only independently priced paths participate in ranking, serialization and
/// ordinary iteration. Unpriced edges carry no amounts and no single-route slot.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(transparent)]
pub struct Candidates<Q> {
    quoted: Vec<Q>,
    #[serde(skip)]
    pairs: Vec<(usize, Vec<Edge>)>,
    #[serde(skip)]
    supplements: usize,
}

impl<Q> Candidates<Q> {
    pub fn deferred(&self) -> &[(usize, Vec<Edge>)] { &self.pairs }

    // Only appending preserves every existing deferred index and seed.
    pub(super) fn append_supplement(&mut self, quote: Q) {
        self.quoted.push(quote);
        self.supplements += 1;
    }

    pub fn main_candidates(&self) -> Self where Q: Clone {
        Self {
            quoted: self.quoted[..self.quoted.len().saturating_sub(self.supplements)].to_vec(),
            pairs: self.pairs.clone(),
            supplements: 0,
        }
    }
}
impl<Q> Deref for Candidates<Q> {
    type Target = Vec<Q>;
    fn deref(&self) -> &Self::Target { &self.quoted }
}
impl<Q> DerefMut for Candidates<Q> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.pairs.clear(); // A caller may now replace or reorder the indexed routes.
        self.supplements = 0;
        &mut self.quoted
    }
}
impl<Q> IntoIterator for Candidates<Q> {
    type Item = Q;
    type IntoIter = std::vec::IntoIter<Q>;
    fn into_iter(self) -> Self::IntoIter { self.quoted.into_iter() }
}
impl<'a, Q> IntoIterator for &'a Candidates<Q> {
    type Item = &'a Q;
    type IntoIter = std::slice::Iter<'a, Q>;
    fn into_iter(self) -> Self::IntoIter { self.iter() }
}
impl<'a, Q> IntoIterator for &'a mut Candidates<Q> {
    type Item = &'a mut Q;
    type IntoIter = std::slice::IterMut<'a, Q>;
    fn into_iter(self) -> Self::IntoIter { self.iter_mut() }
}

pub trait Sealed<Q> {}
impl<Q, T: AsRef<[Q]> + ?Sized> Sealed<Q> for T {}
impl<Q> Sealed<Q> for Candidates<Q> {}

pub trait CandidatePaths<Q>: Sealed<Q> {
    fn priced(&self) -> &[Q];
    fn deferred(&self) -> &[(usize, Vec<Edge>)] { &[] }
    fn supplement_count(&self) -> usize { 0 }
}
impl<Q, T: AsRef<[Q]> + ?Sized> CandidatePaths<Q> for T {
    fn priced(&self) -> &[Q] { self.as_ref() }
}
impl<Q> CandidatePaths<Q> for Candidates<Q> {
    fn priced(&self) -> &[Q] { self }
    fn deferred(&self) -> &[(usize, Vec<Edge>)] { &self.pairs }
    fn supplement_count(&self) -> usize { self.supplements }
}

#[derive(Default)]
pub(super) struct Failure {
    pub hop: Cell<usize>,
    pub depth: Cell<usize>,
    pub invalid: Cell<bool>,
}

impl Failure {
    pub fn reset(&self) {
        self.depth.set(0);
        self.hop.set(0);
        self.invalid.set(false);
    }

    pub fn observe(&self, error: &xone_domain::Error) {
        let amount = !missing_ticks(error) && matches!(error.0.as_str(),
            "INSUFFICIENT_OUTPUT" | "INSUFFICIENT_LIQUIDITY" | "V2_SWAP_OUTPUT_REQUIRED"
            | "V2_SWAP_INSUFFICIENT_LIQUIDITY" | "V2_SWAP_RESERVE_OVERFLOW" | "V2_RESERVE_OVERFLOW"
            | "EXACT_OUT_LIQUIDITY_BOUND" | "BALANCER_MULTI_MAX_OUT_RATIO" | "BALANCER_MANAGED_MAX_OUT_RATIO"
            | "BALANCER_MULTI_MAX_IN_RATIO" | "BALANCER_MANAGED_MAX_IN_RATIO"
            | "MANAGED_V2_MAX_OUT_RATIO" | "MANAGED_V2_MAX_IN_RATIO" | "WEIGHTED_MAX_IN_RATIO"
            | "MANAGED_V2_INSUFFICIENT_VAULT_CASH"
            | "MANAGED_V2_INSUFFICIENT_VAULT_WALLET" | "MANAGED_V2_BPT_INSUFFICIENT_BALANCE"
            | "MANAGED_V2_BPT_INSUFFICIENT_REGISTERED_CASH" | "TRIDENT_BENTO_LIQUIDITY"
            | "ORCA_INSUFFICIENT_VAULT" | "ORCA_PARTIAL_FILL" | "ORCA_TWO_HOP_PARTIAL_FILL"
            | "METEORA_INSUFFICIENT_OUTPUT"
            | "METEORA_INSUFFICIENT_LIQUIDITY" | "METEORA_LIQUIDITY_EXHAUSTED"
            | "PUMP_INSUFFICIENT_OUTPUT" | "PUMP_AMM_INSUFFICIENT_OUTPUT"
            | "PUMP_EXACT_OUT_LIQUIDITY" | "PUMP_AMM_EXACT_OUT_LIQUIDITY" | "PUMP_AMM_LIQUIDITY"
            | "CURVE_EXACT_OUT_UNREACHABLE" | "RAYCLMM_PARTIAL_FILL" | "RAYCLMM_LIMIT_ORDER_PARTIAL"
            | "SINGLETON_HOOK_INPUT_TOO_SMALL" | "SINGLETON_HOOK_OUTPUT_TOO_SMALL"
            | "RAYCLMM_INSUFFICIENT_LIQUIDITY" | "SINGLETON_NO_ACTIVE_LIQUIDITY"
            | "V3_NO_ACTIVE_LIQUIDITY" | "LFJ_OUT_OF_LIQUIDITY" | "INFINITY_BIN_OUT_OF_LIQUIDITY"
            | "INFINITY_BIN_PARTIAL_FILL" | "INFINITY_BIN_LIQUIDITY_LIMIT"
            | "INFINITY_BIN_ZERO_OUTPUT" | "INFINITY_BIN_OUTPUT" | "INFINITY_BIN_APP_RESERVE_UNDERFLOW"
            | "V3_PRICE_LIMIT_REACHED" | "SINGLETON_PRICE_LIMIT_REACHED"
            | "SINGLETON_LIQUIDITY_UNDERFLOW" | "SINGLETON_OUTPUT_PRICE_UNDERFLOW");
        if amount {
            self.depth.set(self.depth.get().max(self.hop.get()));
        } else {
            self.invalid.set(true);
        }
    }
}

#[derive(Default)]
pub(super) struct Misses<'a> {
    paths: Vec<(String, Vec<Edge>, usize)>,
    omitted: BTreeSet<(usize, &'a str, &'a str)>,
}

impl<'a> Misses<'a> {
    pub fn record(&mut self, start: &str, path: &[Edge], failure: &Failure, check: &ContinuationCheck<'a>) {
        let depth = failure.depth.get();
        if failure.invalid.get() || !(2..=path.len()).contains(&depth) { return; }
        if self.paths.len() < MAX_FAILURES {
            self.paths.push((start.to_owned(), path.to_vec(), depth));
        } else {
            let graph = check.graph;
            for (pool, from, to) in affected(start, path, depth, check.reverse) {
                if let (Some(id), Some((from, _)), Some((to, _))) = (graph.pool_position(pool),
                    graph.adjacency.get_key_value(from), graph.incoming.get_key_value(to)) {
                    self.omitted.insert((id, from, to));
                }
            }
        }
    }

    pub fn finish<Q>(
        self, quoted: Vec<Q>, edges: impl Fn(&Q) -> &[Edge], check: &ContinuationCheck<'_>,
        budget: Budget, expansions: &mut usize, limited: &mut bool,
    ) -> Result<Candidates<Q>> {
        let mut result = Candidates { quoted, pairs: Vec::new(), supplements: 0 };
        if self.paths.is_empty() { return Ok(result); }
        let mut directions = BTreeMap::new();
        for (i, q) in result.quoted.iter().enumerate() {
            for pair in edges(q).windows(2) {
            let (pool, from, to) = (&pair[1].pool_id, &pair[1].to, &pair[0].to);
                if !self.omitted.is_empty() && check.graph.pool_position(pool)
                    .is_some_and(|id| self.omitted.contains(&(id, from, to))) {
                    *limited = true;
                }
                directions.entry((pool, from.as_str(), to.as_str())).or_insert_with(Vec::new).push(i);
            }
        }
        let mut retained = BTreeSet::new();
        'miss: for (start, path, depth) in self.paths {
            check.execution.check_deadline()?;
            let mut first: Vec<_> = affected(&start, &path, depth, check.reverse)
                .filter_map(|key| directions.get(&key)).flatten().copied().collect();
            if first.is_empty() { continue; }
            first.sort_unstable();
            first.dedup();
            let (from, to) = if check.reverse { (check.target, start.as_str()) }
                else { (path.last().unwrap().to.as_str(), check.target) };
            // A failed beam label may still need a terminal edge. Complete it
            // only after pairing, using spare expansions and the indexed graph.
            let mut add = |candidate: Vec<Edge>, limited: &mut bool| {
                if retained.contains(&candidate) || result.quoted.iter().any(|q| edges(q) == candidate) { return true; }
                if retained.len() >= MAX_DEFERRED { *limited = true; return false; }
                *limited |= first.len() > MAX_PREDECESSORS;
                result.pairs.extend(first.iter().take(MAX_PREDECESSORS).map(|&i| (i, candidate.clone())));
                retained.insert(candidate);
                true
            };
            if from == to {
                if !add(path, limited) { break; }
            } else if path.len() < budget.max_hops {
                let mut slots = BTreeMap::<Option<&str>, BTreeSet<&str>>::new();
                let mut admit = |prev, id| check.execution.max_pools_per_hop.is_none_or(|cap| {
                    let used = slots.entry(prev).or_default();
                    used.contains(id) || (used.len() < cap && used.insert(id))
                });
                let via = check.graph.incoming_edges(to).take(if path.len() + 2 <= budget.max_hops { usize::MAX } else { 0 });
                for last in std::iter::once(None).chain(via.map(Some)) {
                    let end = if let Some((mid, e)) = last {
                        check.execution.check_deadline()?;
                        if *expansions >= budget.max_expansions { *limited = true; break 'miss; }
                        *expansions += 1;
                        if mid == start || mid == check.target || check.excluded.contains_key(&e.pool_id)
                            || path.iter().any(|p| p.to == mid || p.pool_id == e.pool_id) { continue; }
                        mid
                    } else { to };
                    for edge in check.graph.edges_between(from, end) {
                        check.execution.check_deadline()?;
                        if *expansions >= budget.max_expansions { *limited = true; break 'miss; }
                        *expansions += 1;
                        if check.excluded.contains_key(&edge.pool_id) || path.iter().any(|e| e.pool_id == edge.pool_id)
                            || last.is_some_and(|(_, e)| e.pool_id == edge.pool_id) { continue; }
                        let mut steps = std::iter::once(edge).chain(last.map(|(_, e)| e));
                        let head = if check.reverse { steps.next_back() } else { steps.next() }.unwrap();
                        if !admit(None, head.pool_id.as_str())
                            || steps.any(|e| !admit(Some(head.pool_id.as_str()), e.pool_id.as_str())) {
                            *limited = true;
                            continue;
                        }
                        let mut candidate = path.clone();
                        let at = if check.reverse { 0 } else { candidate.len() };
                        candidate.insert(at, edge.clone());
                        if let Some((_, e)) = last { candidate.insert(at + 1, e.clone()); }
                        if !add(candidate, limited) { break 'miss; }
                    }
                }
            }
        }
        Ok(result)
    }
}

// An earlier hop in quote order can also determine the amount that failed
// (e.g. too little output to survive rounding in the next pool).
fn affected<'a>(start: &'a str, path: &'a [Edge], depth: usize, reverse: bool)
    -> impl Iterator<Item = (&'a String, &'a str, &'a str)> {
    (1..depth).map(move |step| {
        let i = if reverse { path.len() - 1 - step } else { step };
        let from = if i == 0 { start } else { &path[i - 1].to };
        (&path[i].pool_id, from, path[i].to.as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::Failure;

    #[test]
    fn amount_failure_is_delayable_but_structure_failure_is_not() {
        let failure = Failure::default();
        failure.hop.set(2);
        failure.observe(&xone_domain::err("ORCA_TWO_HOP_PARTIAL_FILL"));
        assert_eq!(failure.depth.get(), 2);
        assert!(!failure.invalid.get());
        failure.observe(&xone_domain::err("PARTIAL_FILL_UNSUPPORTED"));
        assert!(failure.invalid.get());
    }

    #[test]
    fn reset_clears_all_failure_state() {
        let failure = Failure::default();
        failure.hop.set(3);
        failure.depth.set(2);
        failure.invalid.set(true);
        failure.reset();
        assert_eq!(failure.hop.get(), 0);
        assert_eq!(failure.depth.get(), 0);
        assert!(!failure.invalid.get());
    }
}
