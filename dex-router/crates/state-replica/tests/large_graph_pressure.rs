use std::sync::Arc;
use std::time::Instant;
use xone_domain::{hash, scope_hash, Amount, Record, Snapshot};
use xone_routing::{search, Budget};
use xone_state_replica::{QuoteView, QuoteViewBudget, Replica};

#[cfg(all(target_pointer_width = "64", any(target_os = "linux", target_os = "macos")))]
#[path = "large_graph_pressure/publication_cpu.rs"]
mod publication_cpu;

const CHAIN: &str = "evm:31337";
const OTHER: &str = "evm:31338";
const POOLS: usize = 1024;

fn replica(byte_limit: usize) -> (Replica, Snapshot) {
    replica_with_pools(POOLS, byte_limit)
}

fn replica_with_pools(count: usize, byte_limit: usize) -> (Replica, Snapshot) {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let template = bank.pools[0].clone();
    bank.pools = (0..count)
        .map(|i| {
            let mut pool = template.clone();
            pool.pool_id = format!("0x{:040x}", i + 1);
            pool.token0 = format!("T{i}");
            pool.token1 = format!("T{}", i + 1);
            pool
        })
        .collect();
    bank.reference.scope_hash = scope_hash(&bank.pools).unwrap();
    let r = Replica::with_quote_view_budget(
        vec![
            (CHAIN.into(), "chain-parser-go".into(), 1),
            (OTHER.into(), "chain-parser-go".into(), 1),
        ],
        QuoteViewBudget {
            per_chain_bytes: byte_limit,
            ..QuoteViewBudget::default()
        },
    );
    r.install_baseline(bank.clone()).unwrap();
    (r, bank)
}

fn commit(r: &Replica, bank: &mut Snapshot, reserve: u64, drain_last: bool) {
    r.apply(next_block(bank, reserve, drain_last)).unwrap();
}

fn next_block(bank: &mut Snapshot, reserve: u64, drain_last: bool) -> Record {
    advance_bank(bank, reserve, drain_last);
    record(bank, "BLOCK_COMMIT")
}

fn advance_bank(bank: &mut Snapshot, reserve: u64, drain_last: bool) {
    bank.pools[0].reserve1 = reserve.to_string().parse().unwrap();
    bank.pools.last_mut().unwrap().reserve0 = if drain_last {
        Amount::zero()
    } else {
        "1000000".parse().unwrap()
    };
    advance_reference(bank);
}

fn advance_reference(bank: &mut Snapshot) {
    bank.reference.journal_seq += 1;
    let block = &mut bank.reference.block;
    block.number_or_slot += 1;
    block.parent_hash = block.hash.clone();
    block.hash = format!("0x{:064x}", block.number_or_slot);
    block.timestamp_ms += 1000;
}

fn record(bank: &Snapshot, kind: &str) -> Record {
    Record {
        reference: bank.reference.clone(),
        kind: kind.into(),
        record_id: hash(&bank.reference).unwrap(),
        payload_hash: hash(&bank.pools).unwrap(),
        pools: bank.pools.clone(),
        normalized_facts: None,
    }
}

fn check_quote(view: &QuoteView, reserve: u64) {
    assert!(view.is_valid());
    assert_eq!(view.pools.len(), POOLS);
    check_direction(view, "T0", "T1", 1_000_000, reserve);
    check_direction(view, "T1", "T0", reserve, 1_000_000);
}

fn install_other_chain(r: &Replica, bank: &Snapshot) -> Snapshot {
    let mut other = bank.clone();
    other.reference.block.chain_key = OTHER.into();
    for pool in &mut other.pools {
        pool.chain_key = OTHER.into();
    }
    other.reference.scope_hash = scope_hash(&other.pools).unwrap();
    r.install_baseline(other.clone()).unwrap();
    other
}

fn check_direction(view: &QuoteView, from: &str, to: &str, reserve_in: u64, reserve_out: u64) {
    let quote = search(
        &view.graph,
        &view.pools,
        from,
        to,
        &"10000".parse().unwrap(),
        Budget {
            max_hops: 1,
            max_candidates: 4,
            max_expansions: 16,
            split_parts: 1,
        },
    )
    .unwrap();
    let net = 10_000 * 997;
    let expected = net * reserve_out / (reserve_in * 1000 + net);
    assert_eq!(quote.candidates.len(), 1);
    assert_eq!(quote.candidates[0].edges[0].pool_id, view.pools[0].pool_id);
    assert_eq!(
        quote.candidates[0].amount_out.to_string(),
        expected.to_string()
    );
}

#[test]
fn pinned_large_graph_exhausts_only_its_own_replica_until_readers_release() {
    // Calibrate against two live versions on the independent peer. This
    // avoids depending on pointer width or a particular index layout.
    let (healthy, mut peer_bank) = replica(QuoteViewBudget::default().per_chain_bytes);
    let first = healthy.quote_view(CHAIN).unwrap();
    commit(&healthy, &mut peer_bank, 1_100_000, false);
    let second = healthy.quote_view(CHAIN).unwrap();
    let limit = healthy.quote_view_stats(CHAIN).unwrap().chain_bytes;
    drop((first, second));

    let (slow, mut bank) = replica(limit);
    let h = slow.quote_view(CHAIN).unwrap();
    commit(&slow, &mut bank, 1_100_000, false);
    let child = slow.quote_view(CHAIN).unwrap();
    assert!(Arc::ptr_eq(&h.graph, &child.graph));
    assert_eq!(slow.quote_view_stats(CHAIN).unwrap().chain_bytes, limit);

    for (reserve, drained) in [(1_200_000, false), (1_300_000, true), (1_400_000, false)] {
        commit(&slow, &mut bank, reserve, drained);
        assert_eq!(
            slow.quote_view(CHAIN).unwrap_err().0,
            "QUOTE_VIEW_BUDGET_EXHAUSTED"
        );
        let stats = slow.quote_view_stats(CHAIN).unwrap();
        assert_eq!((stats.chain_views, stats.chain_bytes), (2, limit));
        let head = slow.view(CHAIN).unwrap();
        assert_eq!(head.reference, bank.reference);

        commit(&healthy, &mut peer_bank, reserve, drained);
        let served = healthy.quote_view(CHAIN).unwrap();
        assert_eq!(served.view_id, head.view_id);
        assert!(!Arc::ptr_eq(&served.graph, &head.graph));
        assert!(!served.pools[0].shares_storage(&head.pools[0]));
        check_quote(&served, reserve);
        assert!(Arc::ptr_eq(
            &head.graph.adjacency["T0"],
            &h.graph.adjacency["T0"]
        ));
        let tail = &bank.pools[POOLS - 1];
        let expected_edges = usize::from(!drained);
        for view in [&head, &served] {
            assert_eq!(view.graph.has_pool_edges(&tail.pool_id), !drained);
            assert_eq!(
                view.graph.incoming_edges(&tail.token1).len(),
                expected_edges
            );
            assert_eq!(
                view.graph.edges_between(&tail.token0, &tail.token1).count(),
                expected_edges
            );
        }
        if reserve == 1_200_000 {
            check_quote(&h, 1_000_000);
            check_quote(&child, 1_100_000);
        } else {
            assert!(!h.is_valid() && !child.is_valid());
            assert!(h.graph.has_pool_edges(&h.pools[POOLS - 1].pool_id));
        }
    }

    assert_eq!(healthy.quote_view_stats(CHAIN).unwrap().chain_rejected, 0);
    drop((h, child));
    let released = slow.quote_view_stats(CHAIN).unwrap();
    assert_eq!((released.chain_bytes, released.chain_rejected), (0, 3));
    let recovered = slow.quote_view(CHAIN).unwrap();
    assert_eq!(recovered.reference, bank.reference);
    check_quote(&recovered, 1_400_000);
}

#[test]
fn slow_readers_release_and_reenter_across_repeated_publications_and_reorgs() {
    let cycles = pressure_size("XONE_PRESSURE_CYCLES", 4, 128);
    // Leave room for growing sequence numbers but less than a second pool vector.
    let limit = {
        let (probe, _) = replica(usize::MAX);
        let held = probe.quote_view(CHAIN).unwrap();
        probe.quote_view_stats(CHAIN).unwrap().chain_bytes
            + std::mem::size_of_val(held.pools.as_slice()) / 2
    };
    assert!(QuoteViewBudget::default().per_chain_views > 1);
    let (r, mut bank) = replica(limit);
    let mut other = install_other_chain(&r, &bank);
    let mut peer = r.quote_view(OTHER).unwrap();
    let mut peer_bytes = r.quote_view_stats(OTHER).unwrap().chain_bytes;
    let mut peak = 0;
    let mut reserve = 1_000_000;
    for cycle in 0..cycles {
        let held = r.quote_view(CHAIN).unwrap();
        assert_eq!(held.reference, bank.reference);
        let pinned = r.quote_view_stats(CHAIN).unwrap();
        assert_eq!((pinned.chain_views, pinned.total_views), (1, 2));
        assert_eq!(pinned.total_bytes, pinned.chain_bytes + peer_bytes);
        assert!(pinned.chain_bytes <= limit);
        peak = peak.max(pinned.chain_bytes);

        // Even at cycle 128 a 1,000-unit step changes both integer quotes.
        let middle = reserve + 1_000;
        let next = middle + 1_000;
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| {
                for amount in [middle, next] {
                    commit(&r, &mut bank, amount, false);
                    let head = r.view(CHAIN).unwrap();
                    assert_eq!(head.reference, bank.reference);
                    assert_eq!(head.pools[0].reserve1.to_string(), amount.to_string());
                    assert_ne!(head.pools[0].reserve1, held.pools[0].reserve1);
                    assert_eq!(
                        r.quote_view(CHAIN).unwrap_err().0,
                        "QUOTE_VIEW_BUDGET_EXHAUSTED"
                    );
                }
            });
            check_quote(&held, reserve);
            writer.join().unwrap();
        });
        assert_eq!(held.pools[0].reserve1.to_string(), reserve.to_string());
        check_quote(&held, reserve);

        // Force a fresh admission on the other chain while this one is full.
        let peer_reserve = 1_500_000 + 1_000 * cycle as u64;
        commit(&r, &mut other, peer_reserve, false);
        assert_ne!(peer.reference, other.reference);
        drop(peer);
        peer = r.quote_view(OTHER).unwrap();
        assert_eq!(peer.reference, other.reference);
        check_quote(&peer, peer_reserve);
        let peer_stats = r.quote_view_stats(OTHER).unwrap();
        assert_eq!((peer_stats.chain_views, peer_stats.chain_rejected), (1, 0));
        peer_bytes = peer_stats.chain_bytes;
        if cycle % 2 == 1 {
            bank.reference.journal_seq += 1;
            bank.reference.canonical_epoch += 1;
            r.apply(record(&bank, "REORG_BEGIN")).unwrap();
            assert_eq!(r.quote_view(CHAIN).unwrap_err().0, "CHAIN_NOT_READY");
            assert!(!held.is_valid());
            assert!(held.protocol_views.values().all(|v| !v.is_valid()));
            bank.reference.journal_seq += 1;
            bank.reference.block.hash = format!("0x{:064x}", u64::MAX - cycle as u64);
            r.apply(record(&bank, "REORG_COMMIT")).unwrap();
            assert!(!held.is_valid());
        }
        check_quote(&peer, peer_reserve);
        let denied = r.quote_view_stats(CHAIN).unwrap();
        assert_eq!(denied.chain_bytes, pinned.chain_bytes);
        assert_eq!(denied.total_bytes, pinned.chain_bytes + peer_bytes);
        assert_eq!(denied.chain_rejected, 2 * (cycle + 1));
        assert_eq!(denied.total_rejected, denied.chain_rejected);
        drop(held);
        // Stats sweep dead handles too. Exercise direct retry after both
        // ordinary publication and reorg without an intervening scrape.
        if matches!(cycle % 4, 0 | 3) {
            let released = r.quote_view_stats(CHAIN).unwrap();
            assert_eq!(
                (released.chain_bytes, released.total_bytes),
                (0, peer_bytes)
            );
        }
        reserve = next;
        let recovered = r.quote_view(CHAIN).unwrap();
        assert_eq!(recovered.reference, bank.reference);
        assert_eq!(recovered.pools[0].reserve1, bank.pools[0].reserve1);
        check_quote(&recovered, reserve);
        let admitted = r.quote_view_stats(CHAIN).unwrap();
        assert_eq!((admitted.chain_views, admitted.total_views), (1, 2));
        assert_eq!(admitted.total_bytes, admitted.chain_bytes + peer_bytes);
        peak = peak.max(admitted.chain_bytes);
    }
    assert!(peak <= limit);
    drop(peer);
    let end = r.quote_view_stats(CHAIN).unwrap();
    assert_eq!((end.total_bytes, end.total_views), (0, 0));
    println!(
        "{}",
        serde_json::json!({
            "pools_per_chain": POOLS, "cycles": cycles, "reorgs": cycles / 2,
            "limit_bytes": limit, "peak_chain_bytes": peak, "peer_bytes": peer_bytes,
            "budget_rejections": end.chain_rejected, "released_bytes": end.total_bytes,
        })
    );
}

fn pressure_size(name: &str, default: usize, max: usize) -> usize {
    let value = match std::env::var(name) {
        Ok(raw) => raw.parse().unwrap_or_else(|_| panic!("invalid {name}")),
        Err(std::env::VarError::NotPresent) => default,
        Err(error) => panic!("{name}: {error}"),
    };
    assert!((2..=max).contains(&value), "{name} outside 2..={max}");
    value
}

// Time only Replica::apply, excluding fixture construction and the quote checks.
fn publish_us(replica: &Replica, block: Record) -> u128 {
    let started = Instant::now();
    replica.apply(block).unwrap();
    started.elapsed().as_micros()
}

fn distribution(samples: &[u128]) -> serde_json::Value {
    let mut samples = samples.to_vec();
    samples.sort_unstable();
    let rank = |percent: usize| samples[(samples.len() * percent).div_ceil(100) - 1];
    serde_json::json!({"p50": rank(50), "p95": rank(95), "p99": rank(99), "max": rank(100)})
}

/// Release-only publication profile. The same test is copied into an
/// unmodified baseline checkout and run there, so the comparison never
/// changes production behavior through an environment variable.
#[test]
#[ignore = "opt-in release publication profile for external baseline comparison"]
fn profiled_incremental_release_grid() {
    let repeats = pressure_size("XONE_PROFILE_REPEATS", 100, 1000);
    for count in [1024, 4096, 16384] {
        for changed in [1usize, 20] {
            let (replica, mut bank) = replica_with_pools(count, usize::MAX);
            let mut samples = Vec::with_capacity(repeats);
            for iteration in 0..repeats {
                let reserve = 1_100_000 + iteration as u64;
                for index in 0..changed.min(bank.pools.len()) {
                    bank.pools[index].reserve1 =
                        (reserve + index as u64).to_string().parse().unwrap();
                }
                bank.reference.journal_seq += 1;
                let block = &mut bank.reference.block;
                block.number_or_slot += 1;
                block.parent_hash = block.hash.clone();
                block.hash = format!("0x{:064x}", block.number_or_slot);
                block.timestamp_ms += 1000;
                samples.push(publish_us(&replica, record(&bank, "BLOCK_COMMIT")));
            }
            println!(
                "{}",
                serde_json::json!({
                    "pools": count,
                    "changed_pools": changed,
                    "repeats": repeats,
                    "publish_us": distribution(&samples),
                    "samples_us": samples,
                })
            );
        }
    }
}

// Start with the same decoded inputs. Only the old adapter synthesizes a
// payload hash before handing the record to the replica for verification.
fn journal_us(replica: &Replica, bank: &Snapshot, explicit_record: bool) -> u128 {
    let kind = "BLOCK_COMMIT".to_owned();
    let reference = bank.reference.clone();
    let pools = bank.pools.clone();
    let started = Instant::now();
    if explicit_record {
        replica
            .apply(Record {
                kind,
                reference,
                record_id: String::new(),
                payload_hash: hash(&pools).unwrap(),
                pools,
                normalized_facts: None,
            })
            .unwrap();
    } else {
        replica.apply_journal(kind, reference, pools, None).unwrap();
    }
    started.elapsed().as_micros()
}

#[test]
#[ignore = "opt-in decoded journal comparison with XONE_PRESSURE_POOLS and XONE_PRESSURE_BLOCKS"]
fn scaled_journal_publication() {
    let count = pressure_size("XONE_PRESSURE_POOLS", 4096, 65536);
    let blocks = pressure_size("XONE_PRESSURE_BLOCKS", 20, 1024);
    let (old, mut bank) = replica_with_pools(count, usize::MAX);
    let (new, _) = replica_with_pools(count, usize::MAX);
    let mut explicit = Vec::with_capacity(blocks);
    let mut journal = Vec::with_capacity(blocks);
    for i in 0..blocks {
        let reserve = 1_200_000 + i as u64;
        advance_bank(&mut bank, reserve, false);
        if i % 2 == 0 {
            explicit.push(journal_us(&old, &bank, true));
            journal.push(journal_us(&new, &bank, false));
        } else {
            journal.push(journal_us(&new, &bank, false));
            explicit.push(journal_us(&old, &bank, true));
        }
        let a = old.quote_view(CHAIN).unwrap();
        let b = new.quote_view(CHAIN).unwrap();
        assert_eq!(a.reference, bank.reference);
        assert_eq!(a.reference, b.reference);
        assert_eq!(a.view_id, b.view_id);
        assert_eq!(a.graph_version, b.graph_version);
        assert_eq!(a.pools.as_ref(), &bank.pools);
        assert_eq!(a.pools, b.pools);
        assert_eq!(a.protocol_views.len(), 1);
        assert_eq!(a.protocol_views.len(), b.protocol_views.len());
        for (key, state) in &a.protocol_views {
            let other = &b.protocol_views[key];
            assert!(state.is_valid() && other.is_valid());
            assert_eq!(state.state_hash, other.state_hash);
            assert_eq!(state.view_id, other.view_id);
        }
        check_direction(&a, "T0", "T1", 1_000_000, reserve);
        check_direction(&b, "T0", "T1", 1_000_000, reserve);
    }
    println!(
        "{}",
        serde_json::json!({
            "pools": count,
            "blocks_per_replica": blocks,
            "explicit_record_us": distribution(&explicit),
            "apply_journal_us": distribution(&journal),
        })
    );
}

// Run the single test binary under /usr/bin/time -l for process peak RSS.
// Retention charges below are logical bytes for quote readers only.
#[test]
#[ignore = "opt-in publication pressure with XONE_PRESSURE_POOLS and XONE_PRESSURE_BLOCKS"]
fn scaled_dual_replica_publication() {
    let count = pressure_size("XONE_PRESSURE_POOLS", 4096, 65536);
    let blocks = pressure_size("XONE_PRESSURE_BLOCKS", 20, 1024);
    let (peer, mut independent) = replica_with_pools(count, usize::MAX);
    let limit = {
        let _parent = peer.quote_view(CHAIN).unwrap();
        commit(&peer, &mut independent, 1_100_000, false);
        let _child = peer.quote_view(CHAIN).unwrap();
        peer.quote_view_stats(CHAIN).unwrap().chain_bytes
    };
    let (slow, mut bank) = replica_with_pools(count, limit);
    let parent = slow.quote_view(CHAIN).unwrap();
    let initial_bytes = slow.quote_view_stats(CHAIN).unwrap().chain_bytes;
    commit(&slow, &mut bank, 1_100_000, false);
    let child = slow.quote_view(CHAIN).unwrap();
    assert!(Arc::ptr_eq(&parent.graph, &child.graph));
    assert!(parent.pools[1].shares_storage(&child.pools[1]));
    assert!(!parent.pools[0].shares_storage(&child.pools[0]));
    assert!(limit > initial_bytes);

    let mut pinned_us = Vec::with_capacity(blocks);
    let mut peer_us = Vec::with_capacity(blocks);
    for i in 0..blocks {
        let reserve = 1_200_000 + i as u64;
        pinned_us.push(publish_us(&slow, next_block(&mut bank, reserve, false)));
        peer_us.push(publish_us(
            &peer,
            next_block(&mut independent, reserve, false),
        ));
        assert_eq!(
            slow.quote_view(CHAIN).unwrap_err().0,
            "QUOTE_VIEW_BUDGET_EXHAUSTED"
        );
        let stats = slow.quote_view_stats(CHAIN).unwrap();
        assert_eq!((stats.chain_bytes, stats.chain_views), (limit, 2));
        let head = slow.view(CHAIN).unwrap();
        let served = peer.quote_view(CHAIN).unwrap();
        assert_eq!(head.reference, bank.reference);
        assert_eq!(served.view_id, head.view_id);
        assert_eq!(served.pools.len(), count);
        assert!(!Arc::ptr_eq(&served.graph, &head.graph));
        check_direction(&served, "T0", "T1", 1_000_000, reserve);
        check_direction(&served, "T1", "T0", reserve, 1_000_000);
    }
    assert!(parent.is_valid() && child.is_valid());
    check_direction(&parent, "T0", "T1", 1_000_000, 1_000_000);
    check_direction(&child, "T0", "T1", 1_000_000, 1_100_000);

    // Deliver the epoch barrier to the two consumers at different times.
    let prior = peer.quote_view(CHAIN).unwrap();
    bank.reference.journal_seq += 1;
    bank.reference.canonical_epoch += 1;
    slow.apply(record(&bank, "REORG_BEGIN")).unwrap();
    assert!(!parent.is_valid() && !child.is_valid());
    assert_eq!(slow.quote_view(CHAIN).unwrap_err().0, "CHAIN_NOT_READY");
    assert!(prior.is_valid());
    independent.reference = bank.reference.clone();
    peer.apply(record(&independent, "REORG_BEGIN")).unwrap();
    assert!(!prior.is_valid());
    drop(prior);
    bank.reference.journal_seq += 1;
    bank.reference.block.hash = format!("0x{:064x}", u64::MAX);
    independent.reference = bank.reference.clone();
    slow.apply(record(&bank, "REORG_COMMIT")).unwrap();
    peer.apply(record(&independent, "REORG_COMMIT")).unwrap();
    assert_eq!(
        slow.quote_view(CHAIN).unwrap_err().0,
        "QUOTE_VIEW_BUDGET_EXHAUSTED"
    );
    let retained = slow.quote_view_stats(CHAIN).unwrap();
    assert_eq!(retained.chain_rejected, blocks + 1);
    assert_eq!(retained.chain_bytes, limit);
    drop((parent, child));
    let released = slow.quote_view_stats(CHAIN).unwrap();
    assert_eq!((released.chain_views, released.chain_bytes), (0, 0));
    let recovered = slow.quote_view(CHAIN).unwrap();
    assert_eq!(recovered.reference, bank.reference);
    assert_eq!(recovered.view_id, peer.quote_view(CHAIN).unwrap().view_id);
    check_direction(
        &recovered,
        "T0",
        "T1",
        1_000_000,
        1_200_000 + blocks as u64 - 1,
    );
    assert_eq!(peer.quote_view_stats(CHAIN).unwrap().chain_rejected, 0);
    println!(
        "{}",
        serde_json::json!({
            "pools": count, "blocks_per_replica": blocks,
            "pinned_apply_us": distribution(&pinned_us), "peer_apply_us": distribution(&peer_us),
            "initial_bytes": initial_bytes, "limit_bytes": limit,
            "retained_bytes": retained.chain_bytes, "released_bytes": released.chain_bytes,
            "budget_rejections": retained.chain_rejected,
        })
    );
}

#[test]
fn pinned_graph_shares_unchanged_lists_but_cannot_subsidize_a_full_replacement() {
    let (probe, mut sample) = replica(usize::MAX);
    let first = probe.quote_view(CHAIN).unwrap();
    let base = probe.quote_view_stats(CHAIN).unwrap().chain_bytes;
    commit(&probe, &mut sample, 1_000_000, true);
    let second = probe.quote_view(CHAIN).unwrap();
    assert!(!Arc::ptr_eq(&first.graph, &second.graph));
    let pair = probe.quote_view_stats(CHAIN).unwrap().chain_bytes;

    // Derive a ceiling from independently retained versions. Discount the
    // existing pool sharing, then only the inline bytes of shared outgoing
    // edges. Whole-graph charging cannot meet this bound.
    let unchanged = &first.pools[..POOLS - 1];
    assert!(unchanged
        .iter()
        .zip(second.pools.iter())
        .all(|(a, b)| a.shares_storage(b)));
    let payloads: usize = unchanged
        .iter()
        .map(|pool| {
            std::mem::size_of::<xone_domain::PoolData>() + serde_json::to_vec(pool).unwrap().len()
        })
        .sum();
    let edges: usize = first
        .graph
        .adjacency
        .iter()
        .filter_map(|(key, list)| {
            second
                .graph
                .adjacency
                .get(key)
                .filter(|other| Arc::ptr_eq(list, other))
                .map(|v| v.len())
        })
        .sum();
    assert!(edges >= POOLS);
    drop(first);
    let drained = probe.quote_view_stats(CHAIN).unwrap().chain_bytes;
    let whole = base + drained - payloads;
    let limit = whole - edges * std::mem::size_of::<xone_routing::Edge>();
    println!("pools={POOLS} shared_edges={edges} base={base} drained={drained} shared_payloads={payloads} whole={whole} limit={limit} pair={pair}");
    assert!(pair <= limit && pair > base && pair > drained);
    drop(second);
    assert_eq!(probe.quote_view_stats(CHAIN).unwrap().chain_bytes, 0);

    let (r, mut bank) = replica(limit);
    install_other_chain(&r, &bank);
    let peer = r.quote_view(OTHER).unwrap();
    let peer_bytes = r.quote_view_stats(OTHER).unwrap().chain_bytes;
    let old = r.quote_view(CHAIN).unwrap();
    check_quote(&old, 1_000_000);
    commit(&r, &mut bank, 1_000_000, true);
    let new = r.quote_view(CHAIN).unwrap();
    check_quote(&new, 1_000_000);
    assert!(!old.is_valid());
    let tail = &bank.pools[POOLS - 1];
    for (from, to) in [(&tail.token0, &tail.token1), (&tail.token1, &tail.token0)] {
        assert_eq!(old.graph.edges_between(from, to).count(), 1);
        assert_eq!(new.graph.edges_between(from, to).count(), 0);
        assert_eq!(
            old.graph.incoming_edges(to).len(),
            new.graph.incoming_edges(to).len() + 1
        );
    }
    let duplicate = r.quote_view(CHAIN).unwrap();
    assert!(Arc::ptr_eq(&duplicate, &new));
    drop(new);
    let live = r.quote_view_stats(CHAIN).unwrap();
    assert_eq!((live.chain_views, live.chain_bytes), (2, pair));
    drop(duplicate);
    assert_eq!(r.quote_view_stats(CHAIN).unwrap().chain_bytes, base);

    // Replace every pool identity while preserving the same graph size.
    bank.pools[POOLS - 1].reserve0 = "1000000".parse().unwrap();
    for (index, pool) in bank.pools.iter_mut().enumerate() {
        pool.pool_id = format!("0x{:040x}", POOLS + index + 1);
    }
    bank.reference.online_generation += 1;
    bank.reference.journal_seq += 1;
    bank.reference.scope_hash = scope_hash(&bank.pools).unwrap();
    r.install_baseline(bank.clone()).unwrap();
    assert_eq!(
        r.quote_view(CHAIN).unwrap_err().0,
        "QUOTE_VIEW_BUDGET_EXHAUSTED"
    );
    let failed = r.quote_view_stats(CHAIN).unwrap();
    assert_eq!(
        (
            failed.chain_views,
            failed.chain_bytes,
            failed.chain_rejected
        ),
        (1, base, 1)
    );
    assert_eq!(failed.total_bytes, base + peer_bytes);
    assert_eq!(r.quote_view_stats(OTHER).unwrap().chain_rejected, 0);
    check_quote(&peer, 1_000_000);
    drop(old);
    assert_eq!(r.quote_view_stats(CHAIN).unwrap().chain_bytes, 0);
    let recovered = r.quote_view(CHAIN).unwrap();
    assert_eq!(recovered.reference, bank.reference);
    check_quote(&recovered, 1_000_000);
    let retry = r.quote_view_stats(CHAIN).unwrap();
    println!(
        "full_replacement={} rejected={}",
        retry.chain_bytes, retry.chain_rejected
    );
    assert!(retry.chain_bytes + base > limit);
    drop((peer, recovered));
    assert_eq!(r.quote_view_stats(CHAIN).unwrap().total_bytes, 0);
}
