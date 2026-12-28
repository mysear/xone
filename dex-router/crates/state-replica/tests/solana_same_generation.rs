use xone_domain::{hash, Record, Snapshot};
use xone_state_replica::Replica;

type SnapshotMutation = (&'static str, fn(&mut Snapshot), &'static str);

fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap()
}

fn record(snapshot: &Snapshot) -> Record {
    record_kind(snapshot, "BLOCK_COMMIT")
}

fn record_kind(snapshot: &Snapshot, kind: &str) -> Record {
    Record {
        reference: snapshot.reference.clone(),
        kind: kind.into(),
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        pools: snapshot.pools.clone(),
        normalized_facts: None,
    }
}

#[test]
fn fixed_seed_two_encodings_match_for_2000_steps() {
    use std::collections::BTreeMap;
    let owners = vec![("solana:localnet".into(), "chain-parser-rust".into(), 1)];
    let incremental = Replica::new(owners.clone());
    let full = Replica::new(owners);
    let base = rich_baseline();
    incremental.install_baseline(base.clone()).unwrap();
    full.install_baseline(base.clone()).unwrap();
    let mut expected: BTreeMap<_, _> = base
        .pools
        .iter()
        .map(|pool| (pool.pool_id.clone(), pool.clone()))
        .collect();
    let mut incremental_head = base.clone();
    let mut full_head = base;
    let mut seed = 0x9e37_79b9_u64;
    let mut counts = [0usize; 8];
    for step in 0..2000 {
        seed ^= seed << 7;
        seed ^= seed >> 9;
        let action = seed % 10;
        if action == 8 {
            let mut revoked = incremental_head.clone();
            revoked.reference.journal_seq += 1;
            incremental
                .apply(record_kind(&revoked, "ONLINE_SCOPE_REVOKED"))
                .unwrap();
            let mut full_revoked = full_head.clone();
            full_revoked.reference.journal_seq += 1;
            full.apply(record_kind(&full_revoked, "ONLINE_SCOPE_REVOKED"))
                .unwrap();
            let mut rebase = revoked.clone();
            rebase.reference.journal_seq += 1;
            rebase.reference.online_generation += 1;
            rebase.reference.writer_epoch += 1;
            let mut full_rebase = full_revoked;
            full_rebase.reference.journal_seq += 1;
            full_rebase.reference.online_generation += 1;
            full_rebase.reference.writer_epoch += 1;
            incremental.install_baseline(rebase.clone()).unwrap();
            full.install_baseline(full_rebase.clone()).unwrap();
            incremental_head = rebase.clone();
            full_head = full_rebase;
            counts[6] += 1;
            continue;
        }
        let delta = if seed.is_multiple_of(9) { 5 } else { 1 };
        let mut next = child(&incremental_head, delta, &format!("solana-step-{step}"));
        let mut changed = Vec::new();
        if action <= 5 {
            let count = (seed % 4) as usize;
            for offset in 0..count {
                let index = ((seed >> (offset * 8)) as usize) % next.pools.len();
                let current = next.pools[index]
                    .reserve0
                    .to_string()
                    .parse::<u64>()
                    .unwrap();
                let bump = (seed >> (offset * 4)) % 17 + 1;
                next.pools[index].reserve0 = (current + bump).to_string().parse().unwrap();
                expected.insert(next.pools[index].pool_id.clone(), next.pools[index].clone());
                changed.push(next.pools[index].pool_id.clone());
            }
            let before = incremental.diagnostic_view("solana:localnet").unwrap();
            incremental.apply(record(&next)).unwrap();
            let after = incremental.diagnostic_view("solana:localnet").unwrap();
            for pool in after.pools.iter() {
                if changed.iter().any(|id| id == &pool.pool_id) {
                    let old = before
                        .pools
                        .iter()
                        .find(|p| p.pool_id == pool.pool_id)
                        .unwrap();
                    assert!(!old.shares_storage(pool));
                } else {
                    let old = before
                        .pools
                        .iter()
                        .find(|p| p.pool_id == pool.pool_id)
                        .unwrap();
                    assert!(old.shares_storage(pool));
                }
            }
            let mut full_next = next.clone();
            full_next.reference.online_generation = full_head.reference.online_generation + 1;
            full.install_baseline(full_next.clone()).unwrap();
            incremental_head = next;
            full_head = full_next;
            counts[0] += 1;
            if changed.is_empty() {
                counts[5] += 1;
            }
        } else if action == 6 {
            incremental.apply(record(&incremental_head)).unwrap();
            full.install_baseline(full_head.clone()).unwrap();
            counts[1] += 1;
        } else {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            let reason = seed % 5;
            match reason {
                0 => next.reference.journal_seq += 2,
                1 => next.reference.online_generation += 1,
                2 => next.reference.block.parent_hash = "wrong-parent".into(),
                3 => {
                    next.reference.block.number_or_slot =
                        incremental_head.reference.block.number_or_slot - 1
                }
                _ => next.reference.adapter_set_hash = "changed-adapter".into(),
            }
            let before = incremental.diagnostic_view("solana:localnet").unwrap();
            let expected_error = match reason {
                0 => "JOURNAL_SEQUENCE_GAP",
                1 => "GENERATION_MISMATCH",
                4 => "BLOCK_CONTINUITY",
                _ => "BLOCK_CONTINUITY",
            };
            let result = incremental.apply(record(&next));
            assert!(
                result.is_err(),
                "reason={reason} step={step} head={:?}",
                before.reference
            );
            assert_eq!(result.unwrap_err().0, expected_error);
            let after = incremental.diagnostic_view("solana:localnet").unwrap();
            assert_eq!(after.reference, before.reference);
            assert_eq!(*after.pools, *before.pools);
            counts[2 + reason as usize] += 1;
        }
        let left = incremental.diagnostic_view("solana:localnet").unwrap();
        let right = full.diagnostic_view("solana:localnet").unwrap();
        let left_map: BTreeMap<_, _> = left
            .pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect();
        let right_map: BTreeMap<_, _> = right
            .pools
            .iter()
            .map(|p| (p.pool_id.clone(), p.clone()))
            .collect();
        assert_eq!(left_map, expected);
        assert_eq!(right_map, expected);
        assert_eq!(left.graph.adjacency, right.graph.adjacency);
        let normalize_protocol_views = |views: &xone_state_replica::ProtocolQuoteView| {
            let mut value = serde_json::to_value(views).unwrap();
            if let serde_json::Value::Object(map) = &mut value {
                for key in ["parentViewId", "viewId", "graphVersion", "snapshotRef"] {
                    map.remove(key);
                }
            }
            value
        };
        let left_protocol: Vec<_> = left
            .protocol_views
            .values()
            .map(normalize_protocol_views)
            .collect();
        let right_protocol: Vec<_> = right
            .protocol_views
            .values()
            .map(normalize_protocol_views)
            .collect();
        assert_eq!(left_protocol, right_protocol);
    }
    assert!(
        counts[0] >= 1000
            && counts[1] >= 80
            && counts[2] >= 15
            && counts[3] >= 15
            && counts[4] >= 15
            && counts[5] >= 100
            && counts[6] >= 20
    );
}

fn rich_baseline() -> Snapshot {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = "solana:localnet".into();
    snapshot.reference.block.number_or_slot = 800_000;
    snapshot.reference.block.hash = "11111111111111111111111111111112".into();
    snapshot.reference.block.parent_hash = "11111111111111111111111111111113".into();
    snapshot.reference.block.timestamp_ms = 1_792_022_401_000;
    snapshot.reference.owner_service = "chain-parser-rust".into();
    snapshot.reference.owner_assignment_version = 1;
    for (index, pool) in snapshot.pools.iter_mut().enumerate() {
        pool.chain_key = "solana:localnet".into();
        pool.pool_id = format!("1111111111111111111111111111112{}", index + 1);
        pool.protocol = if index % 2 == 0 {
            "fixture-cpmm"
        } else {
            "fixture-cpmm-alt"
        }
        .into();
    }
    let mut extra = snapshot.pools.clone();
    for (index, pool) in extra.iter_mut().enumerate() {
        pool.pool_id = format!("1111111111111111111111111111113{}", index + 1);
        pool.token0 = if index % 2 == 0 { "A" } else { "B" }.into();
        pool.token1 = if index % 2 == 0 { "B" } else { "C" }.into();
        pool.protocol = "fixture-cpmm".into();
    }
    snapshot.pools.extend(extra);
    snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
    snapshot
}

#[test]
fn checkpoint_restore_replays_jump_tail_and_rejects_a_missing_tail_record() {
    let owners = vec![("solana:localnet".into(), "chain-parser-rust".into(), 1)];
    let replica = Replica::new(owners.clone());
    let base = baseline();
    replica.install_baseline(base.clone()).unwrap();
    let first = child(&base, 5, "solana-checkpoint-child-5");
    replica.apply(record(&first)).unwrap();
    let second = child(&first, 1, "solana-checkpoint-child-6");
    replica.apply(record(&second)).unwrap();
    let third = child(&second, 5, "solana-checkpoint-child-11");
    replica.apply(record(&third)).unwrap();
    let head = replica.diagnostic_view("solana:localnet").unwrap();
    assert_eq!(head.reference, third.reference);

    let restored = Replica::new(owners.clone());
    restored.restore_owner_checkpoint(first.clone()).unwrap();
    restored.apply(record(&second)).unwrap();
    restored.apply(record(&third)).unwrap();
    let restored_head = restored.diagnostic_view("solana:localnet").unwrap();
    assert_eq!(restored_head.reference, head.reference);
    assert_eq!(*restored_head.pools, *head.pools);
    assert_eq!(restored_head.graph.adjacency, head.graph.adjacency);

    let missing_tail = child(&first, 6, "solana-checkpoint-missing-middle");
    let mut missing_tail = missing_tail;
    missing_tail.reference.journal_seq += 1;
    let missing = Replica::new(owners.clone());
    missing.restore_owner_checkpoint(first.clone()).unwrap();
    let err = missing.apply(record(&missing_tail)).unwrap_err();
    assert_eq!(err.0, "JOURNAL_SEQUENCE_GAP");
    assert_eq!(
        missing
            .diagnostic_view("solana:localnet")
            .unwrap()
            .reference,
        first.reference
    );

    let reordered = Replica::new(owners);
    reordered.restore_owner_checkpoint(base.clone()).unwrap();
    let err = reordered.apply(record(&missing_tail)).unwrap_err();
    assert_eq!(err.0, "JOURNAL_SEQUENCE_GAP");
    assert_eq!(
        reordered
            .diagnostic_view("solana:localnet")
            .unwrap()
            .reference,
        base.reference
    );
}

#[test]
fn solana_incremental_update_reuses_unchanged_pool_storage() {
    let mut base = baseline();
    let mut second = base.pools[0].clone();
    second.pool_id = "11111111111111111111111111111115".into();
    base.pools.push(second);
    base.reference.scope_hash = xone_domain::scope_hash(&base.pools).unwrap();
    let replica = Replica::new(vec![(
        "solana:localnet".into(),
        "chain-parser-rust".into(),
        1,
    )]);
    replica.install_baseline(base.clone()).unwrap();
    let previous = replica.diagnostic_view("solana:localnet").unwrap();
    let mut next = child(&base, 1, "solana-one-pool-changed");
    next.pools[0].reserve0 = "1000001".parse().unwrap();
    replica.apply(record(&next)).unwrap();
    let current = replica.diagnostic_view("solana:localnet").unwrap();
    assert!(!previous.pools[0].shares_storage(&current.pools[0]));
    assert!(previous.pools[1].shares_storage(&current.pools[1]));
}

fn child(previous: &Snapshot, delta: u64, hash_value: &str) -> Snapshot {
    let mut next = previous.clone();
    next.reference.journal_seq += 1;
    next.reference.block.number_or_slot += delta;
    next.reference.block.parent_hash = previous.reference.block.hash.clone();
    next.reference.block.hash = hash_value.into();
    next.reference.block.timestamp_ms += delta;
    next
}

#[test]
fn solana_same_generation_accepts_slot_jumps_and_matches_full_baselines() {
    let owners = vec![("solana:localnet".into(), "chain-parser-rust".into(), 1)];
    let incremental = Replica::new(owners.clone());
    let full = Replica::new(owners);
    let base = baseline();
    incremental.install_baseline(base.clone()).unwrap();
    full.install_baseline(base.clone()).unwrap();

    let mut previous = base;
    for (index, (delta, block_hash)) in [
        (1, "solana-child-1"),
        (5, "solana-child-5"),
        (1, "solana-child-6"),
    ]
    .into_iter()
    .enumerate()
    {
        let next = child(&previous, delta, block_hash);
        incremental.apply(record(&next)).unwrap();

        let mut full_snapshot = next.clone();
        full_snapshot.reference.online_generation = (index + 2) as u64;
        full.install_baseline(full_snapshot).unwrap();

        let incremental_view = incremental.quote_view("solana:localnet").unwrap();
        let full_view = full.quote_view("solana:localnet").unwrap();
        assert_eq!(incremental_view.reference.journal_seq, (index + 2) as u64);
        assert_eq!(*incremental_view.pools, *full_view.pools);
        previous = next;
    }
}

#[test]
fn evm_slot_jump_remains_rejected() {
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let replica = Replica::new(vec![("evm:31337".into(), "chain-parser-go".into(), 1)]);
    replica.install_baseline(snapshot.clone()).unwrap();
    let previous_hash = snapshot.reference.block.hash.clone();
    snapshot.reference.journal_seq += 1;
    snapshot.reference.block.number_or_slot += 5;
    snapshot.reference.block.parent_hash = previous_hash;
    snapshot.reference.block.hash = "0xjump".into();
    let error = replica.apply(record(&snapshot)).unwrap_err();
    assert_eq!(error.0, "BLOCK_CONTINUITY");
}

#[test]
fn solana_same_generation_rejects_invalid_records_without_changing_head() {
    let replica = Replica::new(vec![(
        "solana:localnet".into(),
        "chain-parser-rust".into(),
        1,
    )]);
    let base = baseline();
    replica.install_baseline(base.clone()).unwrap();
    let expect_unchanged = |reference: &xone_domain::SnapshotRef, pools: &[xone_domain::Pool]| {
        let head = replica.diagnostic_view("solana:localnet").unwrap();
        assert_eq!(&head.reference, reference);
        assert_eq!(&*head.pools, pools);
    };
    let mut invalid = child(&base, 1, "solana-invalid");
    invalid.reference.journal_seq += 1;
    let err = replica.apply(record(&invalid)).unwrap_err();
    assert_eq!(err.0, "JOURNAL_SEQUENCE_GAP");
    expect_unchanged(&base.reference, &base.pools);

    let mut invalid = child(&base, 1, "solana-invalid-generation");
    invalid.reference.online_generation += 1;
    let err = replica.apply(record(&invalid)).unwrap_err();
    assert_eq!(err.0, "GENERATION_MISMATCH");
    expect_unchanged(&base.reference, &base.pools);

    let cases: [SnapshotMutation; 5] = [
        (
            "parent",
            |s: &mut Snapshot| s.reference.block.parent_hash = "wrong".into(),
            "BLOCK_CONTINUITY",
        ),
        (
            "same-slot",
            |s: &mut Snapshot| s.reference.block.number_or_slot = 800_000,
            "BLOCK_CONTINUITY",
        ),
        (
            "slot-rewind",
            |s: &mut Snapshot| s.reference.block.number_or_slot -= 1,
            "BLOCK_CONTINUITY",
        ),
        (
            "scope",
            |s: &mut Snapshot| s.reference.scope_hash = "changed".into(),
            "SCOPE_HASH_MISMATCH",
        ),
        (
            "adapter",
            |s: &mut Snapshot| s.reference.adapter_set_hash = "changed".into(),
            "BLOCK_CONTINUITY",
        ),
    ];
    for (name, mutate, expected) in cases {
        let mut candidate = child(&base, 1, &format!("solana-invalid-{name}"));
        mutate(&mut candidate);
        let err = replica.apply(record(&candidate)).unwrap_err();
        assert_eq!(err.0, expected, "{name}: {err:?}");
        expect_unchanged(&base.reference, &base.pools);
    }

    let first = child(&base, 1, "solana-writer-two");
    let mut first = first;
    first.reference.writer_epoch = 2;
    replica.apply(record(&first)).unwrap();
    let committed = replica.diagnostic_view("solana:localnet").unwrap();
    let mut old_writer = child(&first, 1, "solana-old-writer");
    old_writer.reference.writer_epoch = 1;
    let err = replica.apply(record(&old_writer)).unwrap_err();
    assert_eq!(err.0, "WRITER_FENCED");
    expect_unchanged(&committed.reference, &committed.pools);

    let duplicate = record(&first);
    replica.apply(duplicate.clone()).unwrap();
    let mut conflict = duplicate;
    conflict.kind = "REORG_COMMIT".into();
    let err = replica.apply(conflict).unwrap_err();
    assert_eq!(err.0, "DUPLICATE_CONTENT_CONFLICT");
    expect_unchanged(&first.reference, &first.pools);

    let lower_generation = Replica::new(vec![(
        "solana:localnet".into(),
        "chain-parser-rust".into(),
        1,
    )]);
    lower_generation.install_baseline(base.clone()).unwrap();
    let mut newer_base = child(&base, 1, "solana-generation-two");
    newer_base.reference.online_generation += 1;
    lower_generation
        .install_baseline(newer_base.clone())
        .unwrap();
    let mut old_generation = child(&newer_base, 1, "solana-old-generation");
    old_generation.reference.online_generation = base.reference.online_generation;
    let err = lower_generation.apply(record(&old_generation)).unwrap_err();
    assert_eq!(err.0, "GENERATION_MISMATCH");
    assert_eq!(
        lower_generation
            .diagnostic_view("solana:localnet")
            .unwrap()
            .reference,
        newer_base.reference
    );

    let content_conflict = Replica::new(vec![(
        "solana:localnet".into(),
        "chain-parser-rust".into(),
        1,
    )]);
    content_conflict.install_baseline(base.clone()).unwrap();
    let mut different_pool = base.clone();
    different_pool.pools[0].reserve0 = "1000001".parse().unwrap();
    let err = content_conflict.apply(record(&different_pool)).unwrap_err();
    assert_eq!(err.0, "DUPLICATE_CONTENT_CONFLICT");
    assert_eq!(
        content_conflict
            .diagnostic_view("solana:localnet")
            .unwrap()
            .reference,
        base.reference
    );
}
