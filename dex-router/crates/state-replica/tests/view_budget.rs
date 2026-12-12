use std::sync::{Arc, Barrier};
use xone_domain::{hash, Record, Snapshot};
use xone_state_replica::{QuoteViewBudget, Replica};

const A: &str = "evm:31337";
const B: &str = "evm:31338";
const EXHAUSTED: &str = "QUOTE_VIEW_BUDGET_EXHAUSTED";

fn snapshot(chain: &str) -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.reference.block.chain_key = chain.into();
    for pool in &mut s.pools {
        pool.chain_key = chain.into();
    }
    s
}

fn limits() -> QuoteViewBudget {
    QuoteViewBudget {
        per_chain_views: 8,
        total_views: 16,
        per_chain_bytes: usize::MAX,
        total_bytes: usize::MAX,
    }
}

fn replica(budget: QuoteViewBudget) -> Replica {
    let chains = [A, B];
    let owners = chains
        .iter()
        .map(|&key| (key.to_owned(), "chain-parser-go".to_owned(), 1))
        .collect();
    let r = Replica::with_quote_view_budget(owners, budget);
    for chain in chains {
        r.install_baseline(snapshot(chain)).unwrap();
    }
    r
}

fn publish(r: &Replica, s: &mut Snapshot, kind: &str) {
    s.reference.journal_seq += 1;
    let block = &mut s.reference.block;
    if kind == "BLOCK_COMMIT" {
        block.number_or_slot += 1;
        block.parent_hash = block.hash.clone();
        block.hash = format!("0x{:064x}", block.number_or_slot);
    } else if kind == "REORG_BEGIN" {
        s.reference.canonical_epoch += 1;
    } else {
        assert_eq!(kind, "REORG_COMMIT");
        block.hash = format!("0x{:064x}", 999);
    }
    r.apply(Record {
        reference: s.reference.clone(),
        kind: kind.into(),
        record_id: hash(&s.reference).unwrap(),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools.clone(),
        normalized_facts: None,
    })
    .unwrap();
}

#[test]
fn unchanged_bank_shares_storage_and_refresh_replaces_only_metadata() {
    let r = replica(limits());
    let mut s = snapshot(A);
    let h = r.quote_view(A).unwrap();
    let first = r.quote_view_stats(A).unwrap().chain_bytes;
    publish(&r, &mut s, "BLOCK_COMMIT");
    let next = r.quote_view(A).unwrap();
    assert_ne!(h.view_id, next.view_id);
    assert!(Arc::ptr_eq(&h.pools, &next.pools));
    assert!(Arc::ptr_eq(&h.graph, &next.graph));
    let both = r.quote_view_stats(A).unwrap();
    assert_eq!(both.chain_views, 2);
    assert!(both.chain_bytes > first);
    drop(h);
    let second = r.quote_view_stats(A).unwrap().chain_bytes;
    assert!(both.chain_bytes > second && both.chain_bytes < first + second);

    s.source = "REFRESHED_CHECKPOINT".into();
    r.restore_owner_checkpoint(s.clone()).unwrap();
    let refreshed = r.quote_view(A).unwrap();
    assert_eq!(next.view_id, refreshed.view_id);
    assert_ne!(next.source, refreshed.source);
    assert_eq!(refreshed.source, s.source);
    assert!(Arc::ptr_eq(&next.pools, &refreshed.pools));
    assert!(Arc::ptr_eq(&next.graph, &refreshed.graph));
    assert_eq!(r.quote_view_stats(A).unwrap().chain_views, 2);

    s.pools[0].reserve0 = "1100000".parse().unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    let changed = r.quote_view(A).unwrap();
    assert!(!Arc::ptr_eq(&changed.pools, &refreshed.pools));
    assert!(Arc::ptr_eq(&changed.graph, &refreshed.graph));
    assert_eq!(*changed.pools, s.pools);
    assert_eq!(next.pools[0].reserve0.to_string(), "1000000");
}

#[test]
fn slow_quotes_cannot_block_publication_or_keep_revoked_banks_valid() {
    let r = replica(QuoteViewBudget {
        per_chain_views: 2,
        ..limits()
    });
    let mut s = snapshot(A);
    let h = r.quote_view(A).unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    let child = r.quote_view(A).unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    assert_eq!(r.quote_view(A).unwrap_err().0, EXHAUSTED);
    assert_eq!(r.view(A).unwrap().reference, s.reference);
    assert!(h.is_valid() && child.is_valid());
    let other = r.quote_view(B).unwrap();
    let stats = r.quote_view_stats(A).unwrap();
    assert_eq!((stats.chain_views, stats.total_views), (2, 3));
    assert_eq!(stats.chain_rejected, 1);

    publish(&r, &mut s, "REORG_BEGIN");
    assert!(!h.is_valid() && !child.is_valid());
    assert!(h.protocol_views.values().all(|v| !v.is_valid()));
    assert_eq!(r.quote_view(A).unwrap_err().0, "CHAIN_NOT_READY");
    publish(&r, &mut s, "REORG_COMMIT");
    assert_eq!(r.last_reference(A).unwrap(), Some(s.reference.clone()));
    assert_eq!(r.quote_view(A).unwrap_err().0, EXHAUSTED);
    assert!(other.is_valid());
    drop(child);
    let replacement = r.quote_view(A).unwrap();
    assert_eq!(replacement.reference, s.reference);
    assert!(replacement.is_valid() && !h.is_valid());
}

#[test]
fn concurrent_readers_charge_one_version_and_final_release_reopens_global_capacity() {
    let r = replica(QuoteViewBudget {
        per_chain_views: 1,
        total_views: 1,
        ..limits()
    });
    let start = Barrier::new(8);
    let mut readers = std::thread::scope(|scope| {
        let handles = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    start.wait();
                    r.quote_view(A).unwrap()
                })
            })
            .collect::<Vec<_>>();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(readers.iter().all(|v| Arc::ptr_eq(v, &readers[0])));
    assert_eq!(r.quote_view_stats(A).unwrap().total_views, 1);
    readers.truncate(1);
    assert_eq!(r.quote_view(B).unwrap_err().0, EXHAUSTED);
    assert_eq!(r.quote_view_stats(B).unwrap().chain_views, 0);
    drop(readers);
    let stats = r.quote_view_stats(A).unwrap();
    assert_eq!((stats.total_bytes, stats.total_views), (0, 0));
    assert!(r.quote_view(B).unwrap().is_valid());
}

#[test]
fn byte_caps_are_inclusive_and_rejected_admissions_leave_no_charge() {
    // Calibrate with the same fixture so the boundary holds on different targets.
    let probe = replica(limits());
    let a = probe.quote_view(A).unwrap();
    let b = probe.quote_view(B).unwrap();
    let stats = probe.quote_view_stats(A).unwrap();
    let bytes = stats.chain_bytes;
    assert!(bytes > 1);
    assert_eq!(
        stats.total_bytes,
        bytes + probe.quote_view_stats(B).unwrap().chain_bytes
    );
    drop((a, b));

    let tiny = replica(QuoteViewBudget {
        per_chain_bytes: bytes - 1,
        ..limits()
    });
    assert_eq!(tiny.quote_view(A).unwrap_err().0, EXHAUSTED);
    assert_eq!(tiny.quote_view_stats(A).unwrap().total_bytes, 0);
    let r = replica(QuoteViewBudget {
        per_chain_bytes: bytes,
        total_bytes: bytes,
        ..limits()
    });
    let held = r.quote_view(A).unwrap();
    assert_eq!(r.quote_view(B).unwrap_err().0, EXHAUSTED);
    assert_eq!(r.quote_view_stats(B).unwrap().total_bytes, bytes);
    drop(held);
    assert_eq!(r.quote_view_stats(B).unwrap().total_bytes, 0);
    assert!(r.quote_view(B).unwrap().is_valid());
}
