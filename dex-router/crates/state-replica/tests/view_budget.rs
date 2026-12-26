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
    replica_for_chains(&chains, budget)
}

fn replica_for_chains(chains: &[&str], budget: QuoteViewBudget) -> Replica {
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

fn hold_versions(
    r: &Replica,
    chain: &str,
    count: usize,
) -> Vec<Arc<xone_state_replica::QuoteView>> {
    let mut held = vec![r.quote_view(chain).unwrap()];
    let mut s = snapshot(chain);
    for _ in 1..count {
        publish(r, &mut s, "BLOCK_COMMIT");
        held.push(r.quote_view(chain).unwrap());
    }
    held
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
fn reordered_commit_shares_only_equal_pools_and_keeps_the_old_order_immutable() {
    let r = replica(limits());
    let old = r.quote_view(A).unwrap();
    let mut s = snapshot(A);
    assert!(!s.pools[0].shares_storage(&old.pools[0]));
    s.pools.reverse();
    s.pools[0].reserve0 = "2200000".parse().unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    let new = r.quote_view(A).unwrap();
    assert_eq!(*new.pools, s.pools);
    assert_eq!(*old.pools, snapshot(A).pools);
    for (i, (before, after)) in old.pools.iter().rev().zip(new.pools.iter()).enumerate() {
        assert_eq!(before.pool_id, after.pool_id);
        assert_eq!(before.shares_storage(after), i != 0);
    }
    s.pools[0].reserve0 = "2300000".parse().unwrap();
    assert_eq!(new.pools[0].reserve0.to_string(), "2200000");
}

#[test]
fn a_partial_update_charges_only_one_new_payload_and_releases_the_old_one() {
    let r = replica(limits());
    let h = r.quote_view(A).unwrap();
    let mut s = snapshot(A);
    s.pools[0].reserve0 = "1100000".parse().unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    let next = r.quote_view(A).unwrap();
    let partial = r.quote_view_stats(A).unwrap().chain_bytes;
    drop(h);
    let single = r.quote_view_stats(A).unwrap().chain_bytes;
    assert!(partial > single);

    // Keep topology, metadata lengths and encoded reserve lengths constant.
    // Replacing all pools must additionally charge the other three payloads.
    let full = replica(limits());
    let original = full.quote_view(A).unwrap();
    let mut all = snapshot(A);
    for pool in &mut all.pools {
        pool.reserve0 = "1100000".parse().unwrap();
    }
    publish(&full, &mut all, "BLOCK_COMMIT");
    let replaced = full.quote_view(A).unwrap();
    let extra: usize = all.pools[1..]
        .iter()
        .map(|p| {
            std::mem::size_of::<xone_domain::PoolData>() + serde_json::to_vec(p).unwrap().len()
        })
        .sum();
    assert_eq!(
        full.quote_view_stats(A).unwrap().chain_bytes,
        partial + extra
    );
    drop(original);
    assert_eq!(full.quote_view_stats(A).unwrap().chain_bytes, single);
    drop((next, replaced));
    assert_eq!(r.quote_view_stats(A).unwrap().chain_bytes, 0);
    assert_eq!(full.quote_view_stats(A).unwrap().chain_bytes, 0);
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
fn one_scrape_reports_chain_local_sharing_and_consistent_global_totals() {
    let r = replica(QuoteViewBudget {
        total_views: 3,
        ..limits()
    });
    let first = r.quote_view(A).unwrap();
    let mut s = snapshot(A);
    s.pools[0].reserve0 = "1100000".parse().unwrap();
    publish(&r, &mut s, "BLOCK_COMMIT");
    let second = r.quote_view(A).unwrap();
    let a_bytes = r.quote_view_stats(A).unwrap().chain_bytes;
    let other = r.quote_view(B).unwrap();
    publish(&r, &mut snapshot(B), "BLOCK_COMMIT");
    assert_eq!(r.quote_view(B).unwrap_err().0, EXHAUSTED);
    let both = r.quote_view_stats_by_chain().unwrap();
    assert_eq!(both.len(), 2);
    for chain in [A, B] {
        assert_eq!(both[chain], r.quote_view_stats(chain).unwrap());
        assert_eq!(both[chain].total_views, 3);
        assert_eq!(both[chain].total_bytes, a_bytes + both[B].chain_bytes);
        assert_eq!(both[chain].total_rejected, 1);
    }
    assert_eq!(both[A].chain_bytes, a_bytes);
    assert_eq!(both[A].chain_rejected, 0);
    assert_eq!(both[B].chain_rejected, 1);
    drop((first, second));
    let idle = r.quote_view_stats_by_chain().unwrap();
    assert_eq!(idle[A].chain_bytes, 0);
    assert_eq!(idle[A].total_bytes, both[B].chain_bytes);
    assert_eq!(idle[B].chain_views, 1);
    assert_eq!(idle[B].chain_bytes, both[B].chain_bytes);
    drop(other);
    assert_eq!(r.quote_view_stats_by_chain().unwrap()[B].total_bytes, 0);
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
        total_bytes: bytes.saturating_mul(2),
        ..limits()
    });
    let held = r.quote_view(A).unwrap();
    let other = r.quote_view(B).unwrap();
    assert!(r.quote_view_stats(B).unwrap().total_bytes <= bytes.saturating_mul(2));
    drop((held, other));
    assert_eq!(r.quote_view_stats(B).unwrap().total_bytes, 0);
    assert!(r.quote_view(B).unwrap().is_valid());
}

#[test]
fn eight_chain_version_floor_survives_four_busy_chains() {
    let chains = [
        "evm:1", "evm:2", "evm:3", "evm:4", "evm:5", "evm:6", "evm:7", "evm:8",
    ];
    let r = replica_for_chains(
        &chains,
        QuoteViewBudget {
            per_chain_views: 32,
            total_views: 128,
            per_chain_bytes: usize::MAX,
            total_bytes: usize::MAX,
        },
    );
    let mut held = Vec::new();
    for chain in &chains[..4] {
        let mut s = snapshot(chain);
        let mut current = vec![r.quote_view(chain).unwrap()];
        for _ in 1..32 {
            publish(&r, &mut s, "BLOCK_COMMIT");
            match r.quote_view(chain) {
                Ok(view) => current.push(view),
                Err(error) => {
                    assert_eq!(error.0, EXHAUSTED);
                    break;
                }
            }
        }
        held.extend(current);
    }
    for chain in &chains[4..] {
        let views = hold_versions(&r, chain, 8);
        assert_eq!(views.len(), 8);
        held.extend(views);
    }
    let stats = r.quote_view_stats_by_chain().unwrap();
    for chain in &chains[4..] {
        assert!(stats[*chain].chain_views >= 8);
    }
    assert!(stats.values().map(|s| s.total_views).all(|n| n <= 128));
    drop(held);
}

#[test]
fn byte_floor_keeps_idle_chains_admissible_after_borrowing() {
    let chains = [
        "evm:11", "evm:12", "evm:13", "evm:14", "evm:15", "evm:16", "evm:17", "evm:18",
    ];
    let probe = replica_for_chains(&chains, QuoteViewBudget::default());
    let first = probe.quote_view(chains[0]).unwrap();
    let one = probe.quote_view_stats(chains[0]).unwrap().chain_bytes;
    drop(first);
    let r = replica_for_chains(
        &chains,
        QuoteViewBudget {
            per_chain_views: 32,
            total_views: 128,
            per_chain_bytes: usize::MAX,
            total_bytes: one.saturating_mul(128),
        },
    );
    let mut held = Vec::new();
    for chain in &chains[..4] {
        let mut s = snapshot(chain);
        for _ in 0..8 {
            let view = r.quote_view(chain).unwrap();
            held.push(view);
            publish(&r, &mut s, "BLOCK_COMMIT");
        }
    }
    for chain in &chains[4..] {
        assert!(r.quote_view(chain).is_ok());
    }
    assert!(r.quote_view_stats(chains[7]).unwrap().total_bytes <= one * 128);
    drop(held);
}

#[test]
fn floor_boundaries_and_chain_count_edge_cases() {
    let one = replica_for_chains(
        &["evm:21"],
        QuoteViewBudget {
            per_chain_views: 1,
            total_views: 1,
            per_chain_bytes: usize::MAX,
            total_bytes: usize::MAX,
        },
    );
    let held = hold_versions(&one, "evm:21", 1);
    let mut s = snapshot("evm:21");
    publish(&one, &mut s, "BLOCK_COMMIT");
    assert_eq!(one.quote_view("evm:21").unwrap_err().0, EXHAUSTED);
    drop(held);

    let fewer = replica_for_chains(
        &["evm:22", "evm:23", "evm:24"],
        QuoteViewBudget {
            per_chain_views: 4,
            total_views: 2,
            per_chain_bytes: usize::MAX,
            total_bytes: usize::MAX,
        },
    );
    let a = fewer.quote_view("evm:22").unwrap();
    let b = fewer.quote_view("evm:23").unwrap();
    assert_eq!(fewer.quote_view("evm:24").unwrap_err().0, EXHAUSTED);
    drop((a, b));
}
