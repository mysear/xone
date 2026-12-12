use std::sync::Arc;
use xone_domain::{hash, scope_hash, Amount, Record, Snapshot};
use xone_routing::{search, Budget};
use xone_state_replica::{QuoteView, QuoteViewBudget, Replica};

const CHAIN: &str = "evm:31337";
const POOLS: usize = 1024;

fn replica(byte_limit: usize) -> (Replica, Snapshot) {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let template = bank.pools[0].clone();
    bank.pools = (0..POOLS)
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
        vec![(CHAIN.into(), "chain-parser-go".into(), 1)],
        QuoteViewBudget {
            per_chain_bytes: byte_limit,
            ..QuoteViewBudget::default()
        },
    );
    r.install_baseline(bank.clone()).unwrap();
    (r, bank)
}

fn commit(r: &Replica, bank: &mut Snapshot, reserve: u64, drain_last: bool) {
    bank.pools[0].reserve1 = reserve.to_string().parse().unwrap();
    bank.pools[POOLS - 1].reserve0 = if drain_last {
        Amount::zero()
    } else {
        "1000000".parse().unwrap()
    };
    bank.reference.journal_seq += 1;
    let block = &mut bank.reference.block;
    block.number_or_slot += 1;
    block.parent_hash = block.hash.clone();
    block.hash = format!("0x{:064x}", block.number_or_slot);
    block.timestamp_ms += 1000;
    r.apply(Record {
        reference: bank.reference.clone(),
        kind: "BLOCK_COMMIT".into(),
        record_id: hash(&bank.reference).unwrap(),
        payload_hash: hash(&bank.pools).unwrap(),
        pools: bank.pools.clone(),
        normalized_facts: None,
    })
    .unwrap();
}

fn check_quote(view: &QuoteView, reserve: u64) {
    assert!(view.is_valid());
    assert_eq!(view.pools.len(), POOLS);
    let quote = search(
        &view.graph,
        &view.pools,
        "T0",
        "T1",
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
    let expected = net * reserve / (1_000_000 * 1000 + net);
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
