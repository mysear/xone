//! Admission bounds for quote readers. Publication and recovery do not take
//! the retention lock. A reader may keep a revoked view alive but cannot use
//! that view to bypass the ordinary epoch and readiness checks.
use super::{QuoteView, Replica};
use serde::Serialize;
use std::{
    collections::{BTreeMap, HashMap},
    io::{self, Write},
    mem::size_of,
    sync::{Arc, Weak},
};
use xone_domain::{err, Pool, PoolData, Result};
use xone_routing::GraphStorage;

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
    graph: GraphStorage,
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
        self.estimated.graph = match previous {
            Some(old) if Arc::ptr_eq(&old.graph, &self.graph) => old.estimated.graph.clone(),
            _ => self.graph.estimated_storage(),
        };
        self.estimated.metadata = size_of::<Self>().saturating_add(encoded(&(
            &self.reference,
            &self.view_id,
            self.policy(),
            &self.source,
            &self.history_gaps,
            &self.history_gap_archive,
            &self.protocol_views,
        ))?);
        Ok(Arc::new(self))
    }
}

#[derive(Default)]
pub(super) struct Retained {
    readers: Vec<Reader>,
    chains: BTreeMap<String, ChainUsage>,
    total_bytes: usize,
    rejected: BTreeMap<String, usize>,
    total_rejected: usize,
}

// No strong references to the quoted view, graph or bank. Allocation addresses
// below are opaque bookkeeping keys, never dereferenced. A dead reader can only
// debit its original entries. Before comparing a new allocation we pin the new
// head and sweep *all* expired readers under the ledger lock. An old allocation
// live at that sweep cannot have its address reused by the already pinned head.
struct Reader {
    view: Weak<QuoteView>,
    chain: String,
    bank: usize,
    graph: usize,
    // Keep just the publication's size table for the final debit. The
    // underlying graph may already be gone when this reader is swept.
    graph_parts: Arc<[(usize, usize)]>,
    metadata: usize,
}

struct Charge {
    refs: usize,
    bytes: usize,
}

#[derive(Default)]
struct ChainUsage {
    views: usize,
    bytes: usize,
    // Nonzero-sized Arc payloads have distinct addresses while live.
    // Each bank owns one reference per pool and each graph one per
    // shared component, regardless of the number of admitted versions.
    charges: HashMap<usize, Charge>,
    banks: HashMap<usize, Box<[usize]>>,
}

impl ChainUsage {
    fn bank_bytes(view: &QuoteView) -> usize {
        view.pools
            .capacity()
            .saturating_mul(size_of::<Pool>())
            .saturating_add(std::mem::size_of_val(view.estimated.payloads.as_ref()))
    }

    // Preflight without allocating ledger entries. Graph parts are unique
    // within a published graph, as are pool payloads within a bank.
    fn additional(&self, reader: &Reader, view: &QuoteView) -> Option<usize> {
        let mut bytes = reader.metadata;
        if !self.charges.contains_key(&reader.graph) {
            bytes = bytes
                .checked_add(view.estimated.graph.private_bytes)?
                .checked_add(std::mem::size_of_val(reader.graph_parts.as_ref()))?;
            for &(id, size) in reader.graph_parts.iter() {
                if !self.charges.contains_key(&id) {
                    bytes = bytes.checked_add(size)?;
                }
            }
        }
        if !self.banks.contains_key(&reader.bank) {
            bytes = bytes.checked_add(Self::bank_bytes(view))?;
            for (pool, size) in view.pools.iter().zip(view.estimated.payloads.iter()) {
                if !self.charges.contains_key(&pool.storage_id().addr()) {
                    bytes = bytes.checked_add(*size)?;
                }
            }
        }
        Some(bytes)
    }

    fn add(&mut self, key: usize, bytes: usize) {
        self.charges
            .entry(key)
            .or_insert(Charge { refs: 0, bytes })
            .refs += 1;
    }

    fn admit(&mut self, reader: &Reader, view: &QuoteView, bytes: usize) {
        self.views += 1;
        self.bytes += bytes;
        self.add(
            reader.graph,
            view.estimated.graph.private_bytes + std::mem::size_of_val(reader.graph_parts.as_ref()),
        );
        if self.charges[&reader.graph].refs == 1 {
            for &(id, size) in reader.graph_parts.iter() {
                self.add(id, size);
            }
        }
        self.add(reader.bank, Self::bank_bytes(view));
        if self.charges[&reader.bank].refs == 1 {
            let mut ids = Vec::with_capacity(view.pools.len());
            for (pool, size) in view.pools.iter().zip(view.estimated.payloads.iter()) {
                let id = pool.storage_id().addr();
                self.add(id, *size);
                ids.push(id);
            }
            self.banks.insert(reader.bank, ids.into_boxed_slice());
        }
    }

    fn remove(&mut self, key: usize) -> bool {
        let charge = self.charges.get_mut(&key).expect("admitted allocation");
        charge.refs -= 1;
        if charge.refs != 0 {
            return false;
        }
        self.bytes -= charge.bytes;
        self.charges.remove(&key);
        true
    }

    fn release(&mut self, reader: &Reader) {
        self.views -= 1;
        self.bytes -= reader.metadata;
        if self.remove(reader.graph) {
            for &(id, _) in reader.graph_parts.iter() {
                self.remove(id);
            }
        }
        if self.remove(reader.bank) {
            for id in self.banks.remove(&reader.bank).expect("admitted bank") {
                self.remove(id);
            }
        }
    }
}

impl Retained {
    fn stats(&self, chain: &str) -> QuoteViewStats {
        let local = self.chains.get(chain);
        QuoteViewStats {
            chain_views: local.map_or(0, |c| c.views),
            chain_bytes: local.map_or(0, |c| c.bytes),
            total_views: self.readers.len(),
            total_bytes: self.total_bytes,
            chain_rejected: self.rejected.get(chain).copied().unwrap_or_default(),
            total_rejected: self.total_rejected,
        }
    }

    fn sweep(&mut self, views: &BTreeMap<String, Arc<QuoteView>>) {
        self.readers.retain(|reader| {
            // The publication slot alone is not a quote reader.
            if reader.view.upgrade().is_some_and(|view| {
                Arc::strong_count(&view) != 2
                    || views
                        .get(&reader.chain)
                        .is_none_or(|head| !Arc::ptr_eq(head, &view))
            }) {
                return true;
            }
            let usage = self.chains.get_mut(&reader.chain).expect("admitted chain");
            let before = usage.bytes;
            if usage.views == 1 {
                // Drop the entire map, including spare capacity.
                self.chains.remove(&reader.chain);
                self.total_bytes -= before;
            } else {
                usage.release(reader);
                self.total_bytes -= before - usage.bytes;
            }
            false
        });
        if self.readers.is_empty() {
            self.readers = Vec::new();
        }
    }

    fn admit(
        &mut self,
        head: &Arc<QuoteView>,
        budget: QuoteViewBudget,
        chain_count: usize,
    ) -> Result<()> {
        let chain = &head.reference.block.chain_key;
        let reader = Reader {
            view: Arc::downgrade(head),
            chain: chain.clone(),
            bank: Arc::as_ptr(&head.pools).addr(),
            graph: Arc::as_ptr(&head.graph).addr(),
            graph_parts: head.estimated.graph.shared.clone(),
            metadata: head.estimated.metadata,
        };
        let empty = ChainUsage::default();
        let local = self.chains.get(chain).unwrap_or(&empty);
        let increment = if local.views < budget.per_chain_views
            && self.readers.len() < budget.total_views
        {
            local.additional(&reader, head).filter(|&bytes| {
                let Some(local_capacity) = budget.per_chain_bytes.checked_sub(local.bytes) else {
                    return false;
                };
                let Some(global_capacity) = budget.total_bytes.checked_sub(self.total_bytes) else {
                    return false;
                };
                if bytes > local_capacity || bytes > global_capacity {
                    return false;
                }

                let n = chain_count.max(1);
                let denominator = n.saturating_mul(2);
                let view_floor = if budget.total_views >= n {
                    budget
                        .per_chain_views
                        .min((budget.total_views / denominator.max(1)).max(1))
                } else {
                    0
                };
                let byte_floor = budget
                    .per_chain_bytes
                    .min(budget.total_bytes / denominator.max(1));
                let remaining_views = budget
                    .total_views
                    .saturating_sub(self.readers.len().saturating_add(1));
                let remaining_bytes = budget
                    .total_bytes
                    .saturating_sub(self.total_bytes.saturating_add(bytes));
                let mut reserved_views = 0usize;
                let mut reserved_bytes = 0usize;
                for (other, usage) in &self.chains {
                    if other != chain {
                        reserved_views =
                            reserved_views.saturating_add(view_floor.saturating_sub(usage.views));
                        reserved_bytes =
                            reserved_bytes.saturating_add(byte_floor.saturating_sub(usage.bytes));
                    }
                }
                let configured_others = chain_count.saturating_sub(1);
                let missing = configured_others
                    .saturating_sub(self.chains.keys().filter(|key| *key != chain).count());
                reserved_views = reserved_views.saturating_add(view_floor.saturating_mul(missing));
                reserved_bytes = reserved_bytes.saturating_add(byte_floor.saturating_mul(missing));
                remaining_views >= reserved_views && remaining_bytes >= reserved_bytes
            })
        } else {
            None
        };
        let Some(bytes) = increment else {
            let rejected = self.rejected.entry(chain.clone()).or_default();
            *rejected = rejected.saturating_add(1);
            self.total_rejected = self.total_rejected.saturating_add(1);
            return Err(err("QUOTE_VIEW_BUDGET_EXHAUSTED"));
        };
        self.chains
            .entry(chain.clone())
            .or_default()
            .admit(&reader, head, bytes);
        self.total_bytes += bytes;
        self.readers.push(reader);
        Ok(())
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
        if retained
            .readers
            .iter()
            .any(|r| std::ptr::eq(r.view.as_ptr(), Arc::as_ptr(head)))
        {
            return Ok(head.clone());
        }
        retained.sweep(&views);
        retained.admit(head, self.budget, self.owners.len())?;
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
        retained.sweep(&views);
        Ok(retained.stats(chain))
    }

    /// One reader sweep for the entire metrics scrape, including idle chains.
    pub fn quote_view_stats_by_chain(&self) -> Result<BTreeMap<String, QuoteViewStats>> {
        let views = self.views.read().map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut retained = self
            .retained
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        retained.sweep(&views);
        Ok(self
            .owners
            .keys()
            .map(|chain| (chain.clone(), retained.stats(chain)))
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use xone_domain::Snapshot;

    // Independent full recount, including versions released out of order.
    fn recount(views: &[Arc<QuoteView>]) -> usize {
        let mut banks = HashSet::new();
        let mut pools = HashSet::new();
        let mut graphs = HashSet::new();
        let mut graph_parts = HashSet::new();
        let mut bytes = 0;
        for v in views {
            bytes += v.estimated.metadata;
            if graphs.insert(Arc::as_ptr(&v.graph)) {
                let storage = v.graph.estimated_storage();
                bytes += storage.private_bytes + std::mem::size_of_val(storage.shared.as_ref());
                for &(id, size) in storage.shared.iter() {
                    if graph_parts.insert(id) {
                        bytes += size;
                    }
                }
            }
            if banks.insert(Arc::as_ptr(&v.pools)) {
                bytes += v.pools.capacity() * size_of::<Pool>()
                    + std::mem::size_of_val(v.estimated.payloads.as_ref());
                for (pool, size) in v.pools.iter().zip(v.estimated.payloads.iter()) {
                    if pools.insert(pool.storage_id()) {
                        bytes += *size;
                    }
                }
            }
        }
        bytes
    }

    #[test]
    fn incremental_charges_match_recount_through_turnover_and_rejection() {
        let snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        let chain = snapshot.reference.block.chain_key.clone();
        let replica = Replica::new(vec![(chain.clone(), "chain-parser-go".into(), 1)]);
        replica.install_baseline(snapshot).unwrap();
        let mut held = vec![replica.quote_view(&chain).unwrap()];
        let mut ledger = Retained::default();
        let budget = QuoteViewBudget::default();
        ledger.admit(&held[0], budget, 1).unwrap();
        let published = replica.views.read().unwrap();
        for i in 1..=64 {
            let previous = held.last().unwrap();
            let mut next = (**previous).clone();
            if i % 2 == 0 {
                let pools = Arc::make_mut(&mut next.pools);
                let index = i / 2 % pools.len();
                pools[index].reserve0 = (1200000 + i).to_string().parse().unwrap();
            }
            if i % 5 == 0 {
                // Sparse edits retain only part of the previous graph.
                let pool = &mut Arc::make_mut(&mut next.pools)[0];
                pool.token1 = format!("new-token-{i}");
                next.graph = Arc::new(previous.graph.update(&next.pools).unwrap().unwrap());
            } else if i % 7 == 0 {
                // A rebuild with equal values shares no graph allocations.
                next.graph = Arc::new(xone_routing::Graph::build(&next.pools).unwrap());
            } else if i % 3 == 0 {
                next.graph = Arc::new((*next.graph).clone());
            }
            let next = next.shared(Some(previous)).unwrap();
            assert_eq!(
                Arc::ptr_eq(&next.graph, &previous.graph),
                Arc::ptr_eq(
                    &next.estimated.graph.shared,
                    &previous.estimated.graph.shared
                )
            );
            if held.len() > 5 {
                held.remove(i % held.len());
            }
            ledger.sweep(&published);
            let before = recount(&held);
            assert_eq!(ledger.stats(&chain).chain_bytes, before);
            let allocations = ledger.chains[&chain].charges.len();
            let tight = QuoteViewBudget {
                total_bytes: before,
                ..budget
            };
            assert_eq!(
                ledger.admit(&next, tight, 1).unwrap_err().0,
                "QUOTE_VIEW_BUDGET_EXHAUSTED"
            );
            assert_eq!(ledger.total_bytes, before);
            assert_eq!(ledger.chains[&chain].charges.len(), allocations);
            ledger.admit(&next, budget, 1).unwrap();
            held.push(next);
            assert_eq!(ledger.total_bytes, recount(&held));
        }
        held.clear();
        ledger.sweep(&published);
        assert_eq!(ledger.total_bytes, 0);
        assert_eq!(ledger.readers.capacity(), 0);
        assert!(ledger.chains.is_empty());
        assert_eq!(ledger.total_rejected, 64);
    }
}
