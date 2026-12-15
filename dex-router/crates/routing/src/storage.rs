use super::{Edge, Graph};
use std::{
    collections::HashSet,
    mem::{size_of, size_of_val},
    sync::Arc,
};

/// Retained storage estimated once when a new graph is published.
/// Map entries and keys are charged per version, even for shared tree nodes.
/// As elsewhere, allocator padding and unused B-tree slots are not modeled.
#[derive(Clone, Debug, Default)]
pub struct GraphStorage {
    /// Includes Graph itself, not the allocation used by this estimate.
    pub private_bytes: usize,
    /// Unique (allocation identity, bytes) pairs. Identities are local to
    /// the process and only meaningful while the originating graph is alive.
    pub shared: Arc<[(usize, usize)]>,
}

fn allocation<T>(value: &Arc<T>, payload: usize) -> (usize, usize) {
    let bytes = size_of::<T>()
        .saturating_add(2 * size_of::<usize>()) // Arc counters
        .saturating_add(payload);
    (Arc::as_ptr(value).addr(), bytes)
}

fn strings<'a>(items: impl Iterator<Item = &'a String>) -> usize {
    items.fold(0usize, |bytes, s| bytes.saturating_add(s.capacity()))
}

fn edge_strings(edge: &Edge) -> usize {
    edge.protocol
        .capacity()
        .saturating_add(edge.pool_id.capacity())
        .saturating_add(edge.to.capacity())
        .saturating_add(edge.from_token.as_ref().map_or(0, String::capacity))
}

impl Graph {
    /// Return the per-version index estimate and emit the shared index payloads.
    fn index_storage(&self, mut emit: impl FnMut((usize, usize))) -> usize {
        let order = self
            .pool_order
            .capacity()
            .saturating_mul(size_of::<String>() + 2 * size_of::<usize>())
            .saturating_add(strings(self.pool_order.iter()));
        emit(allocation(&self.pool_order, order));

        // Values are pointer-sized (Arc or a distinct neighbor count).
        let keys = self
            .adjacency
            .keys()
            .chain(self.intermediate_degrees.keys())
            .chain(self.incoming.keys())
            .chain(self.topologies.keys())
            .chain(self.pool_sources.keys());
        let private = keys.fold(self.chain_key.capacity(), |bytes, key| {
            bytes
                .saturating_add(size_of::<(String, Arc<()>)>())
                .saturating_add(key.capacity())
        });
        for topology in self.topologies.values() {
            let bytes = topology
                .tokens
                .capacity()
                .saturating_mul(size_of::<String>())
                .saturating_add(strings(topology.tokens.iter()))
                .saturating_add(topology.protocol.capacity())
                .saturating_add(topology.token_behavior.capacity());
            emit(allocation(topology, bytes));
        }
        for sources in self.pool_sources.values() {
            let bytes = sources
                .len()
                .saturating_mul(size_of::<String>())
                .saturating_add(strings(sources.iter()));
            emit(allocation(sources, bytes));
        }
        private
    }

    /// Estimate the standalone indexes, excluding edge lists and admission errors.
    pub fn estimated_pool_index_bytes(&self) -> usize {
        let mut shared = 0usize;
        let private = self.index_storage(|(_, bytes)| shared = shared.saturating_add(bytes));
        private.saturating_add(shared)
    }

    pub fn estimated_storage(&self) -> GraphStorage {
        let mut shared = Vec::new();
        let index = self.index_storage(|entry| shared.push(entry));
        let mut private_bytes = size_of_val(self).saturating_add(index);
        for (id, reason) in &self.excluded_pools {
            private_bytes = private_bytes
                .saturating_add(size_of::<(String, String)>())
                .saturating_add(id.capacity())
                .saturating_add(reason.capacity());
        }

        // The builder creates one Arc per bucket. Only outgoing buckets are
        // publicly mutable, so account for possible aliases there as well.
        let mut seen = HashSet::new();
        for edges in self.adjacency.values() {
            if !seen.insert(Arc::as_ptr(edges)) {
                continue;
            }
            let base = edges.capacity().saturating_mul(size_of::<Edge>());
            let bytes = edges
                .iter()
                .fold(base, |n, e| n.saturating_add(edge_strings(e)));
            shared.push(allocation(edges, bytes));
        }
        for edges in self.incoming.values() {
            let base = edges.capacity().saturating_mul(size_of::<(String, Edge)>());
            let bytes = edges.iter().fold(base, |n, (source, e)| {
                n.saturating_add(source.capacity())
                    .saturating_add(edge_strings(e))
            });
            shared.push(allocation(edges, bytes));
        }
        GraphStorage {
            private_bytes,
            shared: shared.into(),
        }
    }
}
