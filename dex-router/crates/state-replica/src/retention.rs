//! Admission bounds for quote readers. Publication and recovery do not take
//! the retention lock. A reader may keep a revoked view alive but cannot use
//! that view to bypass the ordinary epoch and readiness checks.
use super::{QuoteView, Replica};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{self, Write},
    mem::size_of,
    sync::{Arc, Weak},
};
use xone_domain::{err, Pool, PoolData, Result};
use xone_routing::{Edge, Graph};

#[derive(Clone, Copy, Debug)]
pub struct QuoteViewBudget {
    pub per_chain_views: usize,
    pub total_views: usize,
    pub per_chain_bytes: usize,
    pub total_bytes: usize,
}

impl Default for QuoteViewBudget {
    fn default() -> Self {
        Self {
            per_chain_views: 32,
            total_views: 128,
            per_chain_bytes: 512 << 20,
            total_bytes: 2 << 30,
        }
    }
}

#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuoteViewStats {
    pub chain_views: usize,
    pub chain_bytes: usize,
    pub total_views: usize,
    pub total_bytes: usize,
    pub chain_rejected: usize,
    pub total_rejected: usize,
}

#[derive(Default, Clone, Debug)]
pub(super) struct ViewSize {
    // In pool order. Shared with the exact same buffer across publications.
    payloads: Arc<[usize]>,
    graph: usize,
    metadata: usize,
}

// Account for variable-sized protocol payloads without allocating a second
// copy. Encoded size is an estimate of heap content, not allocator RSS.
struct Counter(usize);
impl Write for Counter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0 = self.0.saturating_add(bytes.len());
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encoded(value: &impl Serialize) -> Result<usize> {
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value).map_err(|_| err("QUOTE_VIEW_SIZE_ENCODING"))?;
    Ok(counter.0)
}

impl QuoteView {
    /// A validated snapshot has unique pool IDs. Preserve incoming order even
    /// when the previous publication used different indices for those IDs.
    fn share_pools(&mut self, previous: Option<&Self>) -> Result<()> {
        if let Some(old) = previous.filter(|v| v.pools == self.pools) {
            self.pools = old.pools.clone();
            self.estimated.payloads = old.estimated.payloads.clone();
            return Ok(());
        }
        let mut payloads = Vec::with_capacity(self.pools.len());
        let mut by_id = None;
        for (index, pool) in Arc::make_mut(&mut self.pools).iter_mut().enumerate() {
            if let Some(old) = previous {
                // Most commits keep their order. Build the index only once
                // and only for reordered, inserted or removed pools.
                let position = if old
                    .pools
                    .get(index)
                    .is_some_and(|p| p.pool_id == pool.pool_id)
                {
                    Some(index)
                } else {
                    by_id
                        .get_or_insert_with(|| {
                            old.pools
                                .iter()
                                .enumerate()
                                .map(|(i, p)| (p.pool_id.as_str(), i))
                                .collect::<HashMap<_, _>>()
                        })
                        .get(pool.pool_id.as_str())
                        .copied()
                };
                if let Some(i) = position.filter(|&i| old.pools[i] == *pool) {
                    *pool = old.pools[i].clone();
                    payloads.push(old.estimated.payloads[i]);
                    continue;
                }
            }
            payloads.push(size_of::<PoolData>().saturating_add(encoded(pool)?));
        }
        self.estimated.payloads = payloads.into();
        Ok(())
    }

    pub(super) fn shared(mut self, previous: Option<&Arc<Self>>) -> Result<Arc<Self>> {
        self.share_pools(previous.map(Arc::as_ref))?;
        self.estimated.graph = if let Some(old) =
            previous.filter(|v| Arc::ptr_eq(&v.graph, &self.graph))
        {
            old.estimated.graph
        } else {
            // Count both adjacency directions, including the incoming
            // source token. Different graphs can share individual lists;
            // charging both in that case errs on the side of admission safety.
            let mut bytes = size_of::<Graph>()
                .saturating_add(self.graph.estimated_pool_index_bytes())
                .saturating_add(encoded(&self.graph.excluded_pools)?);
            for (token, edges) in &self.graph.adjacency {
                let outgoing = edges
                    .capacity()
                    .saturating_mul(size_of::<Edge>())
                    .saturating_add(encoded(edges.as_ref())?);
                bytes = bytes
                    .saturating_add(outgoing.saturating_mul(2))
                    .saturating_add(token.len())
                    .saturating_add(
                        edges
                            .len()
                            .saturating_mul(size_of::<String>() + token.len()),
                    );
            }
            bytes
        };
        self.estimated.metadata = size_of::<Self>().saturating_add(encoded(&(
            &self.reference,
            &self.view_id,
            &self.source,
            &self.history_gaps,
            &self.history_gap_archive,
            &self.protocol_views,
            &self.applied_fact_digest,
        ))?);
        Ok(Arc::new(self))
    }
}

#[derive(Default)]
pub(super) struct Retained {
    readers: Vec<Weak<QuoteView>>,
    rejected: BTreeMap<String, usize>,
    total_rejected: usize,
}

#[derive(Default)]
struct Usage {
    chains: BTreeMap<String, ChainUsage>,
    total_views: usize,
    total_bytes: usize,
}

#[derive(Default)]
struct ChainUsage {
    views: usize,
    bytes: usize,
    pools: HashSet<*const Vec<Pool>>,
    payloads: HashSet<*const PoolData>,
    graphs: HashSet<*const Graph>,
}

impl ChainUsage {
    fn charge(&mut self, view: &QuoteView) -> usize {
        let mut bytes = view.estimated.metadata;
        if self.pools.insert(Arc::as_ptr(&view.pools)) {
            bytes = bytes
                .saturating_add(view.pools.capacity().saturating_mul(size_of::<Pool>()))
                .saturating_add(std::mem::size_of_val(view.estimated.payloads.as_ref()));
            for (pool, size) in view.pools.iter().zip(view.estimated.payloads.iter()) {
                if self.payloads.insert(pool.storage_id()) {
                    bytes = bytes.saturating_add(*size);
                }
            }
        }
        if self.graphs.insert(Arc::as_ptr(&view.graph)) {
            bytes = bytes.saturating_add(view.estimated.graph);
        }
        self.views += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        bytes
    }
}

impl Usage {
    fn charge(&mut self, view: &QuoteView) {
        // Deduplication is local to each chain, including when two chains
        // have identical pool IDs or the same shape of routing graph.
        let bytes = self
            .chains
            .entry(view.reference.block.chain_key.clone())
            .or_default()
            .charge(view);
        self.total_views += 1;
        self.total_bytes = self.total_bytes.saturating_add(bytes);
    }

    fn stats(&self, chain: &str, retained: &Retained) -> QuoteViewStats {
        let local = self.chains.get(chain);
        QuoteViewStats {
            chain_views: local.map_or(0, |c| c.views),
            chain_bytes: local.map_or(0, |c| c.bytes),
            total_views: self.total_views,
            total_bytes: self.total_bytes,
            chain_rejected: retained.rejected.get(chain).copied().unwrap_or_default(),
            total_rejected: retained.total_rejected,
        }
    }
}

impl Retained {
    fn usage(&mut self, views: &BTreeMap<String, Arc<QuoteView>>) -> Usage {
        let mut usage = Usage::default();
        self.readers.retain(|reader| {
            let Some(view) = reader.upgrade() else {
                return false;
            };
            // Only this temporary upgrade and the publication slot remain.
            // An older version with one outstanding reader still counts.
            if Arc::strong_count(&view) == 2
                && views
                    .get(&view.reference.block.chain_key)
                    .is_some_and(|head| Arc::ptr_eq(head, &view))
            {
                return false;
            }
            usage.charge(&view);
            true
        });
        usage
    }
}

impl Replica {
    /// Reserve a version once across requests and their cached plans. Always
    /// lock the published views before the reader ledger so the check and
    /// the returned Arc refer to the same committed publication.
    pub fn quote_view(&self, chain: &str) -> Result<Arc<QuoteView>> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let head = views
            .get(chain)
            .filter(|v| v.is_valid() && !v.graph.adjacency.is_empty())
            .ok_or_else(|| err("CHAIN_NOT_READY"))?;
        let mut retained = self
            .retained
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        // An admitted head cannot cost more when another request pins it.
        // Avoid walking the bank on the common same-publication read path.
        let reader = Arc::downgrade(head);
        if retained.readers.iter().any(|r| r.ptr_eq(&reader)) {
            return Ok(head.clone());
        }
        let mut usage = retained.usage(&views);
        usage.charge(head);
        let s = usage.stats(chain, &retained);
        if s.chain_views > self.budget.per_chain_views
            || s.total_views > self.budget.total_views
            || s.chain_bytes > self.budget.per_chain_bytes
            || s.total_bytes > self.budget.total_bytes
        {
            retained
                .rejected
                .insert(chain.to_owned(), s.chain_rejected.saturating_add(1));
            retained.total_rejected = s.total_rejected.saturating_add(1);
            return Err(err("QUOTE_VIEW_BUDGET_EXHAUSTED"));
        }
        retained.readers.push(reader);
        Ok(head.clone())
    }

    pub fn quote_view_stats(&self, chain: &str) -> Result<QuoteViewStats> {
        if !self.owners.contains_key(chain) {
            return Err(err("UNKNOWN_CHAIN"));
        }
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut retained = self
            .retained
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        Ok(retained.usage(&views).stats(chain, &retained))
    }

    /// One reader sweep for the entire metrics scrape, including idle chains.
    pub fn quote_view_stats_by_chain(&self) -> Result<BTreeMap<String, QuoteViewStats>> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut retained = self
            .retained
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let usage = retained.usage(&views);
        Ok(self
            .owners
            .keys()
            .map(|chain| (chain.clone(), usage.stats(chain, &retained)))
            .collect())
    }
}
