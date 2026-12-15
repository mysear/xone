use xone_domain::{hash, scope_hash, Record, Snapshot};
use xone_state_replica::Replica;
fn snapshot() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}
fn replica() -> Replica {
    Replica::new(vec![("evm:31337".into(), "chain-parser-go".into(), 1)])
}

#[test]
fn canonical_selection_matches_json_hash_in_physical_and_protocol_orders() {
    let mut s = snapshot();
    s.pools[0].token0 = "<>&\u{2028}\u{2029}\"\\\n€".into();
    let unit = Record {
        reference: s.reference,
        kind: "BLOCK_COMMIT".into(),
        normalized_facts: None,
        record_id: "next".into(),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools,
    };
    let encoded = unit.validated_pool_encoding().unwrap();
    let original = (0..unit.pools.len()).collect::<Vec<_>>();
    for indices in [original, vec![2, 0, 1], vec![0], vec![1, 1], vec![]] {
        let selected = indices.iter().map(|&i| &unit.pools[i]).collect::<Vec<_>>();
        assert_eq!(
            encoded.selection_hash(&indices).unwrap(),
            hash(&selected).unwrap()
        );
    }
    assert_eq!(
        encoded.selection_hash(&[unit.pools.len()]).unwrap_err().0,
        "MISSING_POOL"
    );
}

#[test]
fn bindings_use_physical_order_and_sorted_protocol_membership() {
    let mut s = snapshot();
    s.pools.reverse();
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let r = replica();
    r.install_baseline(s).unwrap();
    let view = r.view("evm:31337").unwrap();
    for (i, p) in view.pools.iter().enumerate() {
        assert_eq!(view.graph.pool_position(&p.pool_id), Some(i));
        let key = format!("{}@{}", p.protocol, p.adapter_version);
        let bindings = view.protocol_bindings([p.pool_id.as_str(); 2]).unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(bindings[&key], view.protocol_views[&key].view_id);
    }
    let id = view.pools[0].pool_id.as_str();
    let mut detached = (*view).clone();
    std::sync::Arc::make_mut(&mut detached.pools).swap(0, 1);
    assert_eq!(
        detached.protocol_bindings([id]).unwrap_err().0,
        "MISSING_POOL"
    );
    assert_eq!(
        view.protocol_bindings(["missing"]).unwrap_err().0,
        "MISSING_POOL"
    );
    r.suspend("evm:31337");
    assert_eq!(
        view.protocol_bindings([id]).unwrap_err().0,
        "QUOTE_STATE_CHANGED"
    );
}
#[test]
fn protocol_partitions_are_deterministic_state_bound_and_reorg_revoked() {
    let mut s = snapshot();
    let r = replica();
    r.install_baseline(s.clone()).unwrap();
    let first = r.view("evm:31337").unwrap();
    let another = replica();
    another.install_baseline(s.clone()).unwrap();
    assert_eq!(
        serde_json::to_value(&first.protocol_views).unwrap(),
        serde_json::to_value(&another.view("evm:31337").unwrap().protocol_views).unwrap()
    );
    let old = first.protocol_views.values().next().unwrap().clone();
    assert_eq!(old.parent_view_id, first.view_id);
    assert!(old.is_valid());
    assert!(!old.capabilities.production_ready);
    s.reference.block.number_or_slot += 1;
    s.reference.journal_seq += 1;
    s.reference.block.parent_hash = s.reference.block.hash.clone();
    s.reference.block.hash = "next".into();
    s.pools[0].reserve0 = "1000099".parse().unwrap();
    let unit = Record {
        reference: s.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        normalized_facts: None,
        record_id: "next".into(),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools.clone(),
    };
    let mut tampered = unit.clone();
    tampered.pools[0].reserve0 = "1000100".parse().unwrap();
    assert_eq!(r.apply(tampered).unwrap_err().0, "PAYLOAD_HASH_MISMATCH");
    assert_eq!(r.view("evm:31337").unwrap().view_id, first.view_id);
    // Ensure equality does not depend on sharing the previous view's storage.
    let detached = serde_json::from_slice(&serde_json::to_vec(&unit).unwrap()).unwrap();
    r.apply(detached).unwrap();
    let next = r.view("evm:31337").unwrap();
    assert_ne!(
        old.view_id,
        next.protocol_views.values().next().unwrap().view_id
    );
    assert_ne!(
        old.state_hash,
        next.protocol_views.values().next().unwrap().state_hash
    );
    assert!(old.is_valid());
    r.suspend("evm:31337");
    assert!(r.view("evm:31337").is_err());
    assert!(!r.diagnostic_view("evm:31337").unwrap().is_valid());
    assert!(!old.is_valid());
    assert!(next.protocol_views.values().all(|p| !p.is_valid()));
}
#[test]
fn unsupported_pool_is_visible_without_disabling_qualified_protocol_scope() {
    let mut s = snapshot();
    let mut unknown = s.pools[0].clone();
    unknown.pool_id = "0x9999999999999999999999999999999999999999".into();
    unknown.protocol = "unknown-v4-hook".into();
    unknown.adapter_version = "unknown/1".into();
    s.pools.push(unknown);
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let mut adapters = s
        .pools
        .iter()
        .map(|p| p.adapter_version.clone())
        .collect::<Vec<_>>();
    adapters.sort();
    adapters.dedup();
    s.reference.adapter_set_hash = hash(&adapters).unwrap();
    let r = replica();
    r.install_baseline(s.clone()).unwrap();
    s.pools.reverse();
    s.reference.block.number_or_slot += 1;
    s.reference.journal_seq += 1;
    s.reference.block.parent_hash = s.reference.block.hash.clone();
    s.reference.block.hash = "next".into();
    r.apply(Record {
        reference: s.reference,
        kind: "BLOCK_COMMIT".into(),
        normalized_facts: None,
        record_id: "next".into(),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools,
    })
    .unwrap();
    let view = r.view("evm:31337").unwrap();
    for projection in view.protocol_views.values() {
        let mut group = view
            .pools
            .iter()
            .filter(|p| {
                p.protocol == projection.protocol && p.adapter_version == projection.adapter_version
            })
            .collect::<Vec<_>>();
        group.sort_by_key(|p| &p.pool_id);
        assert_eq!(projection.state_hash, hash(&group).unwrap());
    }
    let unknown = view
        .protocol_views
        .values()
        .find(|p| p.protocol == "unknown-v4-hook")
        .unwrap();
    assert!(unknown.available_pool_ids.is_empty());
    assert_eq!(
        view.protocol_bindings([unknown.pool_ids[0].as_str()])
            .unwrap_err()
            .0,
        "QUOTE_STATE_CHANGED"
    );
    assert!(unknown.capabilities.quote_modes.is_empty());
    assert!(!unknown.capabilities.unsigned_transaction);
    assert_eq!(unknown.excluded_pools.len(), 1);
    assert!(view
        .protocol_views
        .values()
        .any(|p| !p.available_pool_ids.is_empty()));
}
