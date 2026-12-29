use super::*;

#[test]
fn restored_checkpoint_does_not_reuse_suspended_pools() {
    let r = replica();
    let old = r.quote_view(A).unwrap();
    r.suspend(A);
    assert!(!old.is_valid());
    let checkpoint = snapshot(A);
    assert_eq!(*old.pools, checkpoint.pools);
    assert!(!old.pools[0].shares_storage(&checkpoint.pools[0]));
    r.restore_owner_checkpoint(checkpoint).unwrap();
    let restored = r.quote_view(A).unwrap();
    assert!(restored.is_valid());
    assert!(!old.is_valid());
    for (before, after) in old.pools.iter().zip(restored.pools.iter()) {
        assert_eq!(before, after);
        assert!(!before.shares_storage(after), "revoked {}", before.pool_id);
    }
}

fn assert_reuse(old: &QuoteView, new: &QuoteView, expected: &Snapshot) {
    assert_eq!(new.reference, expected.reference);
    assert_eq!(new.pools.len(), expected.pools.len());
    for (index, (pool, input)) in new.pools.iter().zip(&expected.pools).enumerate() {
        assert_eq!(pool.pool_id, input.pool_id, "position {index}");
        assert_eq!(pool.reserve0, input.reserve0, "reserve0 at {index}");
        assert_eq!(pool.fee_numerator, input.fee_numerator, "fee at {index}");
        assert_eq!(pool, input);
        assert_eq!(new.graph.pool_position(&pool.pool_id), Some(index));
        let before = &old.pools[old.graph.pool_position(&input.pool_id).unwrap()];
        assert!(!before.shares_storage(input));
        assert_eq!(before.shares_storage(pool), before == input, "pool {index}");
    }
    // All pools in this fixture belong to a single protocol projection.
    let mut ordered = expected.pools.iter().collect::<Vec<_>>();
    ordered.sort_by_key(|p| &p.pool_id);
    assert_eq!(new.protocol_views.len(), 1);
    assert_eq!(
        new.protocol_views.values().next().unwrap().state_hash,
        hash(&ordered).unwrap()
    );
}

#[test]
fn decoded_baseline_and_commit_reuse_only_equal_pool_ids() {
    for baseline in [false, true] {
        for reorder in [false, true] {
            let r = replica();
            let old = r.quote_view(A).unwrap();
            let mut next = child(A);
            next.pools[1].fee_numerator += 1;
            if reorder {
                next.pools.reverse();
            }
            if baseline {
                next.reference.online_generation += 1;
                r.install_baseline(next.clone()).unwrap();
            } else {
                r.apply(record("BLOCK_COMMIT", &next)).unwrap();
            }
            let new = r.quote_view(A).unwrap();
            assert_reuse(&old, &new, &next);
            assert_eq!(Arc::ptr_eq(&new.graph, &old.graph), !reorder);
            assert_eq!(*old.pools, snapshot(A).pools);
        }
    }
}

#[test]
fn consecutive_state_updates_share_the_latest_bank_and_recheck_cow() {
    let r = replica();
    let initial = r.quote_view(A).unwrap();
    let mut current = initial.clone();
    for index in [0, 1, 2, 3] {
        let mut next = snapshot(A);
        next.reference = current.reference.clone();
        next.reference.journal_seq += 1;
        let block = &mut next.reference.block;
        block.number_or_slot += 1;
        block.parent_hash = block.hash.clone();
        block.hash = format!("0x{:064x}", block.number_or_slot);
        next.pools =
            serde_json::from_slice(&serde_json::to_vec(current.pools.as_ref()).unwrap()).unwrap();
        next.pools[index].fee_numerator += 1;
        r.apply(record("BLOCK_COMMIT", &next)).unwrap();
        let new = r.quote_view(A).unwrap();
        assert_reuse(&current, &new, &next);
        assert!(Arc::ptr_eq(&new.graph, &initial.graph));
        assert_eq!(new.graph_version, initial.graph_version);
        current = new;
    }
    let mut cow = current.pools.clone();
    Arc::make_mut(&mut cow)[2].fee_denominator = 0;
    assert!(!cow[2].shares_storage(&current.pools[2]));
    let mut duplicate = snapshot(A);
    duplicate.reference = current.reference.clone();
    duplicate.pools = (*cow).clone();
    duplicate.reference.scope_hash.clear();
    let mut bad = record("BLOCK_COMMIT", &duplicate);
    bad.payload_hash.clear();
    assert_eq!(r.apply(bad).unwrap_err().0, "PAYLOAD_HASH_MISMATCH");
    assert_eq!(
        r.apply(record("BLOCK_COMMIT", &duplicate)).unwrap_err().0,
        "INVALID_FEE"
    );
    duplicate.pools = (*current.pools).clone();
    assert_eq!(
        r.apply(record("BLOCK_COMMIT", &duplicate)).unwrap_err().0,
        "SCOPE_HASH_MISMATCH"
    );
    assert!(Arc::ptr_eq(&current, &r.quote_view(A).unwrap()));
    assert_eq!(current.pools[2].fee_denominator, 1000);
    assert_eq!(*initial.pools, snapshot(A).pools);
}

#[test]
fn same_cursor_fee_conflict_fences_the_unchanged_graph() {
    for baseline in [false, true] {
        let r = replica();
        let old = r.quote_view(A).unwrap();
        let mut s = snapshot(A);
        s.pools[3].fee_numerator += 1;
        if baseline {
            assert_eq!(
                r.install_baseline(s).unwrap_err().0,
                "SNAPSHOT_CONTENT_CONFLICT"
            );
        } else {
            assert_eq!(
                r.apply(record("BLOCK_COMMIT", &s)).unwrap_err().0,
                "DUPLICATE_CONTENT_CONFLICT"
            );
        }
        assert!(!old.is_valid());
        assert!(Arc::ptr_eq(&old, &r.diagnostic_view(A).unwrap()));
        assert_eq!(*old.pools, snapshot(A).pools);
    }
}

#[test]
fn reused_pool_still_has_to_match_the_new_block() {
    let fixture: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/infinity-bin-wire.json"
    ))
    .unwrap();
    let mut bank: Snapshot = serde_json::from_value(fixture["snapshot"].clone()).unwrap();
    let r = Replica::new(vec![(A.into(), "chain-parser-go".into(), 1)]);
    r.install_baseline(bank.clone()).unwrap();
    let old = r.quote_view(A).unwrap();
    assert!(bank.pools[0].shares_storage(&old.pools[0]));
    bank.reference.block = child(A).reference.block;
    bank.reference.journal_seq += 1;
    assert_eq!(
        r.apply(record("BLOCK_COMMIT", &bank)).unwrap_err().0,
        "INFINITY_BIN_SNAPSHOT_BANK"
    );
    assert!(Arc::ptr_eq(&old, &r.quote_view(A).unwrap()));
}

#[test]
fn baseline_scope_shrink_removes_suffix_from_pools_and_graph() {
    let r = replica();
    let mut next = snapshot(A);
    let removed = next.pools.pop().unwrap().pool_id.clone();
    next.reference.online_generation += 1;
    next.reference.journal_seq += 1;
    next.reference.scope_hash = xone_domain::scope_hash(&next.pools).unwrap();
    r.install_baseline(next.clone()).unwrap();
    let view = r.quote_view(A).unwrap();
    let rebuilt = xone_routing::Graph::build(&next.pools).unwrap();
    assert_eq!(*view.pools, next.pools);
    assert_eq!(view.graph.adjacency, rebuilt.adjacency);
    assert!(!view.pools.iter().any(|pool| pool.pool_id == removed));
    assert!(view.graph.adjacency.values().all(|edges| edges.iter().all(|edge| edge.pool_id != removed)));
}
