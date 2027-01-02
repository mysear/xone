//! Bounded full-order search after the primary beam has finished. Intermediate
//! prices are ordering hints only. Only an ordinary terminal replay can append.
use super::{Candidates, Edge, Funds, Graph, SearchExecution};
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap, VecDeque},
    time::Instant,
};
use xone_domain::{err, Amount, Pool, Result};
use xone_protocol_math::v2_complete;
use xone_protocol_math::work_budget::{traversal_usage, with_traversal_deadline, TraversalUsage};

fn requeue_pair<T>(active: &mut VecDeque<T>, item: T) {
    active.push_back(item);
}

pub const MAX_SUPPLEMENT_LABELS: usize = 2;
pub const MAX_SUPPLEMENT_BFS_EDGES: usize = 32_768;
pub const MAX_SUPPLEMENT_PRICES: usize = 4096;
pub const MAX_SUPPLEMENT_VERIFICATIONS: usize = 8;
pub const MAX_SUPPLEMENT_CANDIDATES: usize = 4;
pub const SUPPLEMENT_TIME_DIVISOR: u32 = 4;
pub const SUPPLEMENT_REQUEST_TIME_DIVISOR: u32 = 8;

/// Select the supplementary-search deadline without consulting the clock.
///
/// When primary candidates exist, the refinement cutoff remains the preferred
/// quarter-share. A hard request deadline contributes an eighth-share reserve,
/// which keeps supplementation useful when the cutoff has already elapsed.
/// The returned deadline is always bounded by the hard deadline.
pub fn supplement_until(
    now: Instant,
    cutoff: Option<Instant>,
    hard: Option<Instant>,
    has_candidates: bool,
) -> Option<Instant> {
    if !has_candidates {
        return None;
    }
    let preferred_end = match (cutoff, hard) {
        (Some(cutoff), Some(hard)) => Some(cutoff.min(hard)),
        (Some(cutoff), None) => Some(cutoff),
        (None, Some(hard)) => Some(hard),
        (None, None) => None,
    };
    let preferred = preferred_end.map(|end| {
        now + end.saturating_duration_since(now) / SUPPLEMENT_TIME_DIVISOR
    });
    let reserve = hard.map(|end| {
        now + end.saturating_duration_since(now) / SUPPLEMENT_REQUEST_TIME_DIVISOR
    });
    let until = match (preferred, reserve) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => return None,
    };
    hard.map_or(Some(until), |end| Some(until.min(end)))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SupplementStats {
    pub ran: bool,
    pub added: usize,
    pub prices: usize,
    pub verifications: usize,
    pub bfs_edges: usize,
    pub price_limit_hit: bool,
    pub verification_limit_hit: bool,
    pub bfs_limit_hit: bool,
    pub candidate_limit_hit: bool,
    pub deadline_hit: bool,
    pub traversal_limit_hit: bool,
    pub traversal_consumed: u64,
}

impl SupplementStats {
    // Both searches run inside the original candidate half of the traversal
    // budget. Keep its charges in the request but report the two phases apart.
    pub(super) fn main_traversal(&self, mut phase: Option<TraversalUsage>) -> Option<TraversalUsage> {
        if let Some(usage) = phase.as_mut().filter(|_| self.ran) {
            usage.consumed -= self.traversal_consumed;
            // We do not start when the primary phase is already exhausted.
            usage.exhausted = false;
        }
        phase
    }
}

pub(super) struct Request<'a> {
    pub graph: &'a Graph,
    pub state: &'a BTreeMap<String, Pool>,
    pub excluded: &'a BTreeMap<String, String>,
    pub execution: &'a SearchExecution<'a>,
    pub start: &'a str,
    pub target: &'a str,
    pub reverse: bool,
    pub amount: &'a Amount,
    pub hops: usize,
    pub cutoff: Option<Instant>,
    pub truncated: bool,
}

struct Work<'a> {
    execution: &'a SearchExecution<'a>,
    until: Option<Instant>,
    stats: SupplementStats,
    availability_checks: usize,
}

impl Work<'_> {
    fn available(&mut self) -> Result<bool> {
        let poll = self.availability_checks == 0 || self.availability_checks.is_multiple_of(64);
        self.availability_checks += 1;
        if poll {
            self.execution.check_deadline()?;
            self.stats.deadline_hit |= self.until.is_some_and(|end| Instant::now() >= end);
            self.stats.traversal_limit_hit |=
                traversal_usage().is_some_and(|u| u.exhausted || u.consumed >= u.limit);
        }
        Ok(!self.stats.deadline_hit && !self.stats.traversal_limit_hit)
    }

    fn price<T>(&mut self, quote: impl FnOnce() -> Result<T>) -> Result<Option<T>> {
        self.execution.check_deadline()?;
        if self.until.is_some_and(|end| Instant::now() >= end) {
            self.stats.deadline_hit = true;
            return Ok(None);
        }
        match quote() {
            Ok(q) => Ok(Some(q)),
            Err(e) if e.0 == "TRAVERSAL_BUDGET_EXHAUSTED" => {
                self.stats.traversal_limit_hit = true;
                Ok(None)
            }
            Err(e) if e.0 == "BUDGET_EXHAUSTED" => {
                // A nested math deadline uses the same code as the hard
                // request deadline. The latter was checked above and wins.
                if self.until.is_none_or(|end| Instant::now() < end) {
                    return Err(e);
                }
                self.stats.deadline_hit = true;
                Ok(None)
            }
            Err(e) if matches!(e.0.as_str(),
                "MISSING_POOL" | "PATH_PROTOCOL_MISMATCH" | "PATH_TOKEN_CONTINUITY"
                | "EXACT_IN_GRAPH_TOKEN_BINDING" | "EXACT_OUT_GRAPH_TOKEN_BINDING"
                | "EXACT_OUT_GRAPH_PROTOCOL_BINDING" | "CROSS_CHAIN_ROUTE") => Err(e),
            Err(_) => Ok(None), // An infeasible amount or unsupported route.
        }
    }
}

#[derive(Clone)]
struct Label<'a> {
    // In search order. Store references, not pool states or cloned path data.
    path: Vec<(&'a str, &'a Edge)>,
    amount: Amount,
}

fn neighbors<'a>(
    graph: &'a Graph,
    token: &str,
    reverse: bool,
) -> impl Iterator<Item = (&'a str, &'a Edge)> {
    let outgoing = graph.adjacency.get(token).filter(|_| !reverse);
    let incoming = graph.incoming.get(token).filter(|_| reverse);
    outgoing.into_iter().flat_map(|v| v.iter().map(|e| (e.to.as_str(), e)))
        .chain(incoming.into_iter().flat_map(|v| v.iter().map(|(t, e)| (t.as_str(), e))))
}

#[cfg(test)]
thread_local! {
    static PRIMARY_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl<'a> Request<'a> {
    pub(super) fn append<Q>(
        &self,
        candidates: &mut Candidates<Q>,
        edges: impl Fn(&Q) -> &[Edge],
        value: impl Fn(&Q) -> Option<&Amount>,
        verify: impl Fn(&[Edge]) -> Result<Q>,
    ) -> Result<SupplementStats> {
        #[cfg(test)]
        if PRIMARY_ONLY.get() {
            return Ok(SupplementStats::default());
        }
        if !self.truncated || self.hops < 2 || self.execution.max_pools_per_hop.is_some() {
            return Ok(SupplementStats::default());
        }
        let now = Instant::now();
        let hard = self.execution.control.as_ref().map(|control| control.deadline);
        // A collection of shards may already be able to fill the order.
        let until = supplement_until(now, self.cutoff, hard, !candidates.is_empty());
        let mut work = Work { execution: self.execution, until, stats: SupplementStats::default(), availability_checks: 0 };
        if !work.available()? {
            return Ok(work.stats);
        }
        let before = traversal_usage();
        work.stats.ran = true;
        let mut run = || -> Result<()> {
            let best = candidates.iter().filter_map(&value).min_by(|a, b| self.rank(a, b));
            let mut verified = Vec::new();
            'routes: for label in self.layered(&mut work)? {
                if !work.available()? {
                    break;
                }
                // Independent standard Pair prices cannot improve on replay.
                // Contextual paths (native transfers, shared balances, etc.)
                // must be compared only after replay, even if ranked lower.
                if best.is_some_and(|prior| !self.rank(&label.amount, prior).is_lt())
                    && label.path.iter().all(|(_, edge)| edge.protocol == xone_domain::v2_swap::PROFILE
                        && self.state.get(&edge.pool_id).is_some_and(|pool| pool.token_behavior == "standard"))
                {
                    continue;
                }
                let mut path = label.path.into_iter().map(|(_, e)| e.clone()).collect::<Vec<_>>();
                if self.reverse {
                    path.reverse();
                }
                // Native Orca settlement can save an intermediate transfer fee.
                // Give it a separate replay, never infer its result from two swaps.
                let mut native = None;
                let mut i = 0;
                while i + 1 < path.len() {
                    if super::can_quote_orca_pair(self.state, &path[i], &path[i + 1]) {
                        native.get_or_insert_with(|| path.clone())[i].orca_two_hop = true;
                        i += 1;
                    }
                    i += 1;
                }
                for route in native.iter().chain(std::iter::once(&path)) {
                    if candidates.iter().any(|q| edges(q) == route) {
                        continue;
                    }
                    if !work.available()? || work.stats.verification_limit_hit {
                        break 'routes;
                    }
                    work.stats.verifications += 1;
                    work.stats.verification_limit_hit =
                        work.stats.verifications == MAX_SUPPLEMENT_VERIFICATIONS;
                    let Some(quote) = work.price(|| verify(route))? else { continue };
                    let Some(amount) = value(&quote) else { continue };
                    if best.is_none_or(|prior| self.rank(amount, prior).is_lt()) {
                        verified.push((amount.clone(), quote));
                    }
                }
            }
            verified.sort_by(|a, b| self.rank(&a.0, &b.0).then_with(|| edges(&a.1).cmp(edges(&b.1))));
            for (_, quote) in verified.into_iter().take(MAX_SUPPLEMENT_CANDIDATES) {
                candidates.append_supplement(quote);
                work.stats.added += 1;
            }
            work.stats.candidate_limit_hit = work.stats.added == MAX_SUPPLEMENT_CANDIDATES;
            Ok(())
        };
        match until.or(hard) {
            Some(end) => with_traversal_deadline(end, run)?,
            None => run()?,
        }
        work.available()?;
        if let (Some(start), Some(end)) = (before, traversal_usage()) {
            work.stats.traversal_consumed = end.consumed - start.consumed;
        }
        Ok(work.stats)
    }

    fn rank(&self, a: &Amount, b: &Amount) -> Ordering {
        if self.reverse { a.cmp(b) } else { b.cmp(a) }
    }

    fn label_cmp(&self, a: &Label<'_>, b: &Label<'_>) -> Ordering {
        self.rank(&a.amount, &b.amount).then_with(|| {
            a.path.iter().map(|(_, edge)| edge).cmp(b.path.iter().map(|(_, edge)| edge))
        })
    }

    // No sorting or whole-graph indexing before the edge cap. A partial BFS
    // cannot prove absence. Discard it entirely, so pool order at the cutoff
    // cannot affect which branches survive.
    fn distances(&self, work: &mut Work<'_>) -> Result<Option<HashMap<&'a str, usize>>> {
        let mut distance = HashMap::from([(self.target, 0)]);
        let mut queue = VecDeque::from([(self.target, 0)]);
        let max_depth = self.hops.saturating_sub(1);
        while let Some((token, depth)) = queue.pop_front() {
            if depth >= max_depth {
                break;
            }
            for (next, edge) in neighbors(self.graph, token, !self.reverse) {
                if work.stats.bfs_edges == MAX_SUPPLEMENT_BFS_EDGES || !work.available()? {
                    return Ok(None);
                }
                work.stats.bfs_edges += 1;
                work.stats.bfs_limit_hit = work.stats.bfs_edges == MAX_SUPPLEMENT_BFS_EDGES;
                if !self.excluded.contains_key(&edge.pool_id) {
                    distance.entry(next).or_insert_with(|| {
                        queue.push_back((next, depth + 1));
                        depth + 1
                    });
                }
            }
        }
        Ok(Some(distance))
    }

    fn layered(&self, work: &mut Work<'_>) -> Result<Vec<Label<'a>>> {
        let distances = self.distances(work)?;
        let initial = Label { path: Vec::new(), amount: self.amount.clone() };
        let mut frontier = HashMap::from([(self.start, vec![initial])]);
        let mut complete = Vec::new();
        for depth in 1..=self.hops {
            if frontier.is_empty() || !work.available()? {
                break;
            }
            let mut next = HashMap::<&str, Vec<Label>>::new();
            // Graph::update_rows preserves input pool order in both indexes.
            // Visit token pairs lexically. Edges are sorted only when the
            // price cap can make their order observable.
            let mut pairs = HashMap::<(&str, &str), Vec<&Edge>>::new();
            // HashMap removes the per-edge address comparisons from the hot
            // path. Keep the former lexical token order explicitly so the
            // generated pair and label order remains deterministic.
            let mut frontier_tokens = frontier.keys().copied().collect::<Vec<_>>();
            frontier_tokens.sort_unstable();
            for from in frontier_tokens {
                let final_edges = if depth == self.hops {
                    if self.reverse {
                        self.graph.edges_between(self.target, from).map(|edge| (self.target, edge)).collect::<Vec<_>>()
                    } else {
                        self.graph.edges_between(from, self.target).map(|edge| (self.target, edge)).collect::<Vec<_>>()
                    }
                } else {
                    neighbors(self.graph, from, self.reverse).collect::<Vec<_>>()
                };
                for (to, edge) in final_edges {
                    if !work.available()? {
                        return Ok(complete);
                    }
                    if to == self.start || (depth == self.hops && to != self.target)
                        || distances.as_ref().is_some_and(|d| d.get(to).is_none_or(|&n| n > self.hops - depth))
                        || self.excluded.contains_key(&edge.pool_id)
                    {
                        continue;
                    }
                    pairs.entry((from, to)).or_default().push(edge);
                }
            }
            let mut pair_list = pairs.into_iter().collect::<Vec<_>>();
            // A pair is priced once for every retained label at its frontier
            // token. Include already charged prices from earlier layers when
            // deciding whether pool order can affect recall. If this worst-case
            // count fits, every edge is visited and preserving graph order is
            // both deterministic and cheaper than sorting thousands of pools.
            let layer_prices = pair_list.iter().fold(0usize, |total, ((from, _), edges)| {
                total.saturating_add(
                    frontier.get(from).map_or(0, |labels| labels.len().saturating_mul(edges.len())),
                )
            });
            let sort_edges = work.stats.prices.saturating_add(layer_prices) > MAX_SUPPLEMENT_PRICES;
            pair_list.sort_unstable_by(|((from_a, to_a), _), ((from_b, to_b), _)| {
                from_a.cmp(from_b).then_with(|| to_a.cmp(to_b))
            });
            let mut active = VecDeque::new();
            for ((from, to), mut edges) in pair_list {
                if !work.available()? {
                    return Ok(complete);
                }
                if sort_edges {
                    edges.sort_unstable_by(|a, b| a.pool_id.cmp(&b.pool_id));
                }
                active.push_back((frontier.get(from).expect("frontier token"), to, edges.into_iter()));
            }
            while let Some((labels, to, mut edges)) = active.pop_front() {
                let Some(edge) = edges.next() else { continue };
                for label in labels {
                    if !work.available()? || work.stats.price_limit_hit {
                        return Ok(complete);
                    }
                    if label.path.iter().any(|(seen, prior)| *seen == to || prior.pool_id == edge.pool_id) {
                        continue;
                    }
                    let pool = self.state.get(&edge.pool_id).ok_or_else(|| err("MISSING_POOL"))?;
                    let terminal = to == self.target;
                    let last = if self.reverse { depth == 1 } else { terminal };
                    let funds = self.execution.funds.map(|f| Funds {
                        sender: f.sender,
                        recipient: if last { f.recipient } else { f.sender },
                    });
                    work.stats.prices += 1;
                    work.stats.price_limit_hit = work.stats.prices == MAX_SUPPLEMENT_PRICES;
                    let Some(amount) = work.price(|| self.hop(pool, edge, &label.amount, funds))? else { continue };
                    let (bucket, cap) = if terminal {
                        (&mut complete, MAX_SUPPLEMENT_VERIFICATIONS)
                    } else {
                        (next.entry(to).or_default(), MAX_SUPPLEMENT_LABELS)
                    };
                    let mut path = label.path.clone();
                    path.push((to, edge));
                    let candidate = Label { path, amount };
                    let slot = bucket.partition_point(|q| self.label_cmp(q, &candidate).is_lt());
                    if slot < cap {
                        bucket.insert(slot, candidate);
                        bucket.truncate(cap);
                    }
                }
                if edges.len() > 0 {
                    requeue_pair(&mut active, (labels, to, edges));
                }
            }
            frontier = next;
        }
        Ok(complete)
    }

    fn hop(&self, pool: &Pool, edge: &Edge, amount: &Amount, funds: Option<Funds<'_>>) -> Result<Amount> {
        let zero = edge.zero_for_one;
        if (pool.protocol == xone_domain::v2_swap::PROFILE || pool.has_pancake_v2_swap())
            && pool.multi_asset.is_none() && pool.slipstream_context.is_none()
        {
            // These profiles settle at the bank clock in both directions and always fill in full.
            return if self.reverse {
                v2_complete::quote_exact_out_amount(pool, amount, zero)
            } else {
                v2_complete::quote_exact_in_amount(pool, amount, zero)
            };
        }
        if self.reverse {
            return super::exact_out::quote_edge(pool, edge, amount, funds).map(|(q, _)| q.amount_in);
        }
        let q = if pool.protocol == xone_domain::pancake_bsc_lm::PROFILE {
            xone_protocol_math::pancake_bsc_lm::quote_exact_in(pool, amount, zero)?
        } else if pool.protocol == xone_domain::pancake_lm::PROFILE {
            xone_protocol_math::pancake_lm::quote_exact_in(pool, amount, zero)?
        } else if let Some(slipstream) = &pool.slipstream_context {
            let origin = funds.map_or(slipstream.view_origin.as_str(), |f| f.sender);
            xone_protocol_math::slipstream_context::quote_exact_in(pool, amount, zero, origin)?
        } else if pool.multi_asset.is_some() {
            let token = super::exact_in_input_token(pool, edge)?;
            if token == pool.pool_id || edge.to == pool.pool_id {
                // Reuse BPT context selection on this one hop and this pool only.
                return super::evaluate_path_in_place(
                    &mut BTreeMap::from([(edge.pool_id.clone(), pool.clone())]),
                    std::slice::from_ref(edge), amount, funds, None, &Default::default(),
                );
            }
            xone_protocol_math::multi_asset::quote_exact_in_tokens(pool, amount, token, &edge.to)?
        } else {
            xone_protocol_math::quote_exact_in(pool, amount, zero)?
        };
        if q.consumed_in != *amount || q.remaining_in != Amount::zero() {
            return Err(err("PARTIAL_FILL_UNSUPPORTED"));
        }
        Ok(q.amount_out)
    }
}

#[cfg(test)]
mod tests {
    use super::{requeue_pair, supplement_until, SupplementStats, Work};
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::time::{Duration, Instant};
    use crate::{SearchControl, SearchExecution};

    #[test]
    fn requeue_pair_rotates_after_one_edge() {
        let mut active = VecDeque::from([0, 1]);
        let first = active.pop_front().unwrap();
        requeue_pair(&mut active, first);
        assert_eq!(active.into_iter().collect::<Vec<_>>(), vec![1, 0]);
    }

    #[test]
    fn price_propagates_cancellation_errors() {
        let cancelled = AtomicBool::new(true);
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() + std::time::Duration::from_secs(10) }),
            funds: None,
        };
        let mut work = Work { execution: &execution, until: None, stats: SupplementStats::default(), availability_checks: 0 };
        let error = work.price(|| Ok::<_, xone_domain::Error>(1)).unwrap_err();
        assert_eq!(error.0, "BUDGET_EXHAUSTED");
    }

    #[test]
    fn available_propagates_cancellation_errors() {
        let cancelled = AtomicBool::new(true);
        let execution = SearchExecution {
            max_pools_per_hop: None,
            control: Some(SearchControl { cancel: &cancelled, deadline: Instant::now() + Duration::from_secs(10) }),
            funds: None,
        };
        let mut work = Work { execution: &execution, until: None, stats: SupplementStats::default(), availability_checks: 0 };
        let error = work.available().unwrap_err();
        assert_eq!(error.0, "BUDGET_EXHAUSTED");
    }

    #[test]
    fn supplement_until_is_deterministic_for_deadline_shapes() {
        let now = Instant::now();
        let at = |milliseconds| now + Duration::from_millis(milliseconds);
        assert_eq!(
            supplement_until(now, Some(at(100)), Some(at(200)), true),
            Some(at(25)),
        );
        assert_eq!(supplement_until(now, Some(at(200)), Some(at(80)), true), Some(at(20)));
        // An elapsed cutoff still leaves the hard-deadline eighth-share.
        assert_eq!(
            supplement_until(now, Some(now - Duration::from_millis(1)), Some(at(80)), true),
            Some(at(10)),
        );
        assert_eq!(supplement_until(now, Some(at(80)), None, true), Some(at(20)));
        assert_eq!(supplement_until(now, None, Some(at(80)), true), Some(at(20)));
        assert_eq!(supplement_until(now, None, None, true), None);
        let past = now - Duration::from_millis(1);
        assert_eq!(supplement_until(now, Some(at(80)), Some(past), true), Some(past));
        assert_eq!(supplement_until(now, Some(at(80)), Some(at(200)), false), None);
    }
}
