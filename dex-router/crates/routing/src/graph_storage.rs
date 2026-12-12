use super::*;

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
    assert!(Arc::ptr_eq(&next.topologies, &reordered.topologies));
    assert!(Arc::ptr_eq(&next.pool_sources, &reordered.pool_sources));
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
    assert!(Arc::ptr_eq(&funded.topologies, &drained.topologies));
    assert!(drained.pool_sources.is_empty());
    assert!(funded.estimated_pool_index_bytes() > drained.estimated_pool_index_bytes());
    assert!(drained.estimated_pool_index_bytes() > Graph::default().estimated_pool_index_bytes());
    assert_eq!(
        drained.estimated_pool_index_bytes(),
        Graph::build(&pools).unwrap().estimated_pool_index_bytes()
    );
}
