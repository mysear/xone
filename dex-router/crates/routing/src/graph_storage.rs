use super::*;

mod verified_updates;

fn pool(id: &str, from: &str, to: &str) -> Pool {
    serde_json::from_value(serde_json::json!({
        "chain_key":"evm:31337", "pool_id":id, "protocol":"uniswap-v2",
        "token0":from, "token1":to, "reserve0":"1000000", "reserve1":"1000000",
        "fee_numerator":3, "fee_denominator":1000,
        "adapter_version":"uniswap-v2/1", "token_behavior":"standard"
    }))
    .unwrap()
}

#[test]
fn intermediate_degree_tracks_distinct_active_neighbors_across_updates() {
    let mut pools = vec![
        pool("ab", "A", "B"),
        pool("ab2", "A", "B"),
        pool("bc", "B", "C"),
    ];
    let first = Graph::build(&pools).unwrap();
    assert_eq!(first.degree("B"), 0);
    pools.push(pool("bd", "B", "D"));
    let connected = first.update(&pools).unwrap().unwrap();
    assert_eq!(connected.degree("B"), MIN_INTERMEDIATE_DEGREE);
    assert_eq!(first.degree("B"), 0);
    pools.pop();
    let restored = connected.update(&pools).unwrap().unwrap();
    assert_eq!(restored.intermediate_degrees, first.intermediate_degrees);
}

#[test]
fn graph_storage_identifies_shared_allocations_not_equal_contents() {
    fn allocations(graph: &Graph) -> BTreeMap<usize, usize> {
        let estimate = graph.estimated_storage();
        assert!(estimate.private_bytes >= std::mem::size_of::<Graph>());
        let map: BTreeMap<_, _> = estimate.shared.iter().copied().collect();
        assert_eq!(map.len(), estimate.shared.len());
        assert!(map.values().all(|bytes| *bytes > 0));
        map
    }

    let mut pools = [pool("ab", "A", "B"), pool("cd", "C", "D")];
    let first = Graph::build(&pools).unwrap();
    let old = allocations(&first);
    // Order, two topologies, two source sets, four lists in each direction.
    assert_eq!(old.len(), 13);
    pools[0].token1 = "E".into();
    let next = first.update(&pools).unwrap().unwrap();
    let new = allocations(&next);
    let common: BTreeSet<_> = old
        .keys()
        .filter(|id| new.get(*id) == old.get(*id))
        .copied()
        .collect();
    let expected = [
        Arc::as_ptr(&first.pool_order).addr(),
        Arc::as_ptr(&first.topologies["cd"]).addr(),
        Arc::as_ptr(&first.pool_sources["cd"]).addr(),
        Arc::as_ptr(&first.adjacency["C"]).addr(),
        Arc::as_ptr(&first.adjacency["D"]).addr(),
        Arc::as_ptr(&first.incoming["C"]).addr(),
        Arc::as_ptr(&first.incoming["D"]).addr(),
    ];
    assert_eq!(common, BTreeSet::from(expected));
    let rebuilt = Graph::build(&pools).unwrap();
    assert!(allocations(&rebuilt).keys().all(|id| !new.contains_key(id)));
}

#[test]
fn aliased_outgoing_bucket_does_not_duplicate_or_replace_incoming_charge() {
    let mut graph = Graph::build(&[pool("ab", "A", "B")]).unwrap();
    let first = graph.estimated_storage();
    graph
        .adjacency
        .insert("alias".into(), graph.adjacency["A"].clone());
    let aliased = graph.estimated_storage();
    assert_eq!(first.shared, aliased.shared);
    assert!(first.private_bytes < aliased.private_bytes);

    let bytes = |graph: &Graph, estimate: &GraphStorage| {
        let incoming = Arc::as_ptr(&graph.incoming["B"]).addr();
        estimate
            .shared
            .iter()
            .find(|(id, _)| *id == incoming)
            .unwrap()
            .1
    };
    let before = bytes(&graph, &aliased);
    Arc::make_mut(graph.incoming.get_mut("B").unwrap()).reserve(32);
    assert!(bytes(&graph, &graph.estimated_storage()) > before);
}

#[test]
fn changed_pool_preserves_order_and_untouched_topology() {
    let mut pools = [pool("ab", "A", "B"), pool("ac", "A", "C")];
    let first = Graph::build(&pools).unwrap();
    pools[0].token1 = "D".into();
    let next = first.update(&pools).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first.pool_order, &next.pool_order));
    assert!(Arc::ptr_eq(&first.topologies["ac"], &next.topologies["ac"]));
    assert!(Arc::ptr_eq(
        &first.pool_sources["ac"],
        &next.pool_sources["ac"]
    ));
    assert_ne!(first.topologies["ab"], next.topologies["ab"]);
    assert_eq!(first.adjacency["A"][0].to, "B");
    assert_eq!(next.adjacency["A"][0].to, "D");

    pools.reverse();
    let reordered = next.update(&pools).unwrap().unwrap();
    assert!(next.topologies.ptr_eq(&reordered.topologies));
    assert!(next.pool_sources.ptr_eq(&reordered.pool_sources));
    assert_eq!(reordered.adjacency["A"][0].to, "C");
    assert_eq!(reordered.adjacency, Graph::build(&pools).unwrap().adjacency);
}

#[test]
fn admission_changes_preserve_topology_and_charge_only_active_source_sets() {
    let mut pools = [pool("ab", "A", "B")];
    let funded = Graph::build(&pools).unwrap();
    pools[0].reserve0 = Amount::zero();
    let drained = funded.update(&pools).unwrap().unwrap();
    assert!(Arc::ptr_eq(&funded.pool_order, &drained.pool_order));
    assert!(funded.topologies.ptr_eq(&drained.topologies));
    assert!(drained.pool_sources.is_empty());
    assert!(funded.estimated_pool_index_bytes() > drained.estimated_pool_index_bytes());
    assert!(drained.estimated_pool_index_bytes() > Graph::default().estimated_pool_index_bytes());
    assert_eq!(
        drained.estimated_pool_index_bytes(),
        Graph::build(&pools).unwrap().estimated_pool_index_bytes()
    );
}

#[test]
fn sparse_edit_shares_tree_storage_and_matches_full_rebuild() {
    fn shared_keys<T>(old: &OrdMap<String, T>, new: &OrdMap<String, T>) -> usize {
        // Compare the key objects inside the trees. Sharing only Arc values
        // while cloning every map entry would yield zero here.
        old.keys()
            .filter(|&key| {
                new.get_key_value(key)
                    .is_some_and(|(k, _)| std::ptr::eq(k, key))
            })
            .count()
    }

    let mut pools: Vec<_> = (0..1024)
        .map(|i| pool(&format!("p{i}"), &format!("a{i}"), &format!("b{i}")))
        .collect();
    let first = Graph::build(&pools).unwrap();
    pools[511].token1 = "replacement".into();
    let next = first.update(&pools).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first.pool_order, &next.pool_order));
    assert!(shared_keys(&first.adjacency, &next.adjacency) > first.adjacency.len() * 4 / 5);
    assert!(shared_keys(&first.incoming, &next.incoming) > first.incoming.len() * 4 / 5);
    assert!(shared_keys(&first.topologies, &next.topologies) > first.topologies.len() * 4 / 5);
    assert!(
        shared_keys(&first.pool_sources, &next.pool_sources) > first.pool_sources.len() * 4 / 5
    );
    assert_eq!(first.adjacency["a511"][0].to, "b511");
    assert!(!next.incoming.contains_key("b511"));
    let rebuilt = Graph::build(&pools).unwrap();
    assert_eq!(next.adjacency, rebuilt.adjacency);
    assert_eq!(next.incoming, rebuilt.incoming);
    assert_eq!(next.topologies, rebuilt.topologies);
    assert_eq!(next.pool_sources, rebuilt.pool_sources);
}

#[test]
fn simultaneous_replacement_reorder_and_exclusion_keep_both_directions_ordered() {
    let ab = |id| pool(id, "A", "B");
    let first = Graph::build(&[ab("p"), ab("q"), ab("r"), ab("s"), ab("t")]).unwrap();
    let mut pools = [ab("s"), ab("new"), ab("r"), ab("q"), ab("p")];
    pools[3].reserve0 = Amount::zero();
    let next = first.update(&pools).unwrap().unwrap();
    let rebuilt = Graph::build(&pools).unwrap();
    assert_eq!(next.adjacency, rebuilt.adjacency);
    assert_eq!(next.incoming, rebuilt.incoming);
    assert_eq!(next.topologies, rebuilt.topologies);
    assert_eq!(next.pool_sources, rebuilt.pool_sources);
    assert_eq!(
        next.edges_between("A", "B")
            .map(|edge| edge.pool_id.as_str())
            .collect::<Vec<_>>(),
        ["s", "new", "r", "p"]
    );
}
