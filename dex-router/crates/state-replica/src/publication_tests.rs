use super::*;
use std::{sync::mpsc, thread, time::Duration};

mod validated_pools;

const A: &str = "evm:31337";
const B: &str = "evm:31338";

fn snapshot(chain: &str) -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.reference.block.chain_key = chain.into();
    for pool in &mut s.pools {
        pool.chain_key = chain.into();
    }
    s
}

fn replica() -> Replica {
    let r = Replica::new(
        [A, B]
            .into_iter()
            .map(|key| (key.into(), "chain-parser-go".into(), 1))
            .collect(),
    );
    for chain in [A, B] {
        r.install_baseline(snapshot(chain)).unwrap();
    }
    r
}

fn record(kind: &str, s: &Snapshot) -> Record {
    Record {
        kind: kind.into(),
        reference: s.reference.clone(),
        record_id: hash(&s.reference).unwrap(),
        payload_hash: hash(&s.pools).unwrap(),
        pools: s.pools.clone(),
        normalized_facts: None,
    }
}

fn child(chain: &str) -> Snapshot {
    let mut s = snapshot(chain);
    s.reference.journal_seq += 1;
    let block = &mut s.reference.block;
    block.number_or_slot += 1;
    block.parent_hash = block.hash.clone();
    block.hash = format!("0x{:064x}", block.number_or_slot);
    s.pools[0].reserve0 = "1100000".parse().unwrap();
    s
}

// Rendezvous at graph construction. The timeout only breaks a deadlock
// if a future publisher holds a global lock while it waits for the reader.
fn pause_build(r: &mut Replica) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    let (entered, start) = mpsc::sync_channel(0);
    let (resume, wait) = mpsc::sync_channel(0);
    let wait = Mutex::new(wait);
    r.owners.get_mut(A).unwrap().on_build = Some(Box::new(move || {
        entered.send(()).unwrap();
        wait.lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(15))
            .unwrap();
        Ok(())
    }));
    (start, resume)
}

#[test]
fn staging_a_baseline_or_commit_serves_old_head_and_allows_other_chain_to_advance() {
    for baseline in [false, true] {
        let mut r = replica();
        let (start, resume) = pause_build(&mut r);
        let old = r.quote_view(A).unwrap();
        let mut next = child(A);
        if baseline {
            next.reference.online_generation += 1;
        }
        thread::scope(|scope| {
            let writer = scope.spawn(|| {
                if baseline {
                    r.install_baseline(next.clone())
                } else {
                    r.apply(record("BLOCK_COMMIT", &next))
                }
            });
            start.recv_timeout(Duration::from_secs(15)).unwrap();
            assert!(r.owners[A].publisher.try_lock().is_err());
            assert!(Arc::ptr_eq(&old, &r.quote_view(A).unwrap()));
            assert_eq!(r.last_reference(A).unwrap().as_ref(), Some(&old.reference));
            let other = child(B);
            r.apply(record("BLOCK_COMMIT", &other)).unwrap();
            assert_eq!(r.quote_view(B).unwrap().reference, other.reference);
            resume.send(()).unwrap();
            writer.join().unwrap().unwrap();
        });
        let current = r.quote_view(A).unwrap();
        assert_eq!(current.reference, next.reference);
        assert_eq!(*current.pools, next.pools);
        assert_eq!(old.is_valid(), !baseline);
        assert_eq!(old.pools[0].reserve0.to_string(), "1000000");
    }
}

#[test]
fn a_new_epoch_or_scope_revokes_old_quotes_before_unannounced_rebuilds() {
    for checkpoint in [false, true] {
        for case in ["epoch", "scope", "failed_epoch"] {
            let mut r = replica();
            let old = r.quote_view(A).unwrap();
            let mut next = child(A);
            if !checkpoint || case == "scope" {
                next.reference.online_generation += 1;
            }
            if case == "scope" {
                next.pools.pop().unwrap();
                next.reference.scope_hash = xone_domain::scope_hash(&next.pools).unwrap();
            } else {
                next.reference.canonical_epoch += 1;
            }
            if case == "failed_epoch" {
                for pool in &mut next.pools {
                    pool.protocol = "unknown-v4-hook".into();
                }
            }
            let (start, resume) = pause_build(&mut r);
            let result = thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    if checkpoint {
                        r.restore_owner_checkpoint(next.clone())
                    } else {
                        r.install_baseline(next.clone())
                    }
                });
                start.recv_timeout(Duration::from_secs(15)).unwrap();
                assert!(!old.is_valid());
                assert!(old.protocol_views.values().all(|p| !p.is_valid()));
                assert_eq!(r.quote_view(A).unwrap_err().0, "CHAIN_NOT_READY");
                assert_eq!(r.last_reference(A).unwrap().as_ref(), Some(&old.reference));
                assert!(r.quote_view(B).unwrap().is_valid());
                resume.send(()).unwrap();
                writer.join().unwrap()
            });
            assert!(!old.is_valid());
            if case == "failed_epoch" {
                assert_eq!(result.unwrap_err().0, "NO_QUOTE_CAPABLE_SCOPE");
                assert_eq!(r.quote_view(A).unwrap_err().0, "CHAIN_NOT_READY");
                assert!(r.restore_owner_checkpoint(snapshot(A)).is_err());
                assert_eq!(r.last_reference(A).unwrap().as_ref(), Some(&old.reference));
            } else {
                result.unwrap();
                assert_eq!(r.quote_view(A).unwrap().reference, next.reference);
            }
        }
    }
}

#[test]
fn an_unpublished_replacement_fences_old_checkpoints_and_journal_until_recovered() {
    for retry_same in [false, true] {
        let mut r = replica();
        let old = r.quote_view(A).unwrap();
        let mut next = child(A);
        next.reference.canonical_epoch += 1;
        next.reference.writer_epoch += 1;
        next.reference.online_generation += 1;
        next.reference.journal_seq += 2;
        next.pools.pop().unwrap();
        next.reference.scope_hash = xone_domain::scope_hash(&next.pools).unwrap();
        r.owners.get_mut(A).unwrap().on_build = Some(Box::new(|| Err(err("BUILD_FAILED"))));
        assert_eq!(
            r.install_baseline(next.clone()).unwrap_err().0,
            "BUILD_FAILED"
        );
        r.owners.get_mut(A).unwrap().on_build = None;
        r.suspend(A);
        assert!(r.restore_owner_checkpoint(snapshot(A)).is_err());
        assert_eq!(
            r.apply(record("BLOCK_COMMIT", &child(A))).unwrap_err().0,
            "REANCHOR_REQUIRED"
        );
        for mutate in [
            (|s: &mut Snapshot| s.reference.canonical_epoch -= 1) as fn(&mut Snapshot),
            |s| s.reference.online_generation -= 1,
            |s| s.reference.journal_seq -= 2,
            |s| s.reference.writer_epoch -= 1,
            |s| s.reference.adapter_set_hash.push('a'),
            |s| {
                s.pools.pop().unwrap();
                s.reference.scope_hash = xone_domain::scope_hash(&s.pools).unwrap();
            },
        ] {
            let mut stale = next.clone();
            stale.reference.journal_seq += 1;
            mutate(&mut stale);
            assert_eq!(
                r.restore_owner_checkpoint(stale.clone()).unwrap_err().0,
                "STALE_BASELINE"
            );
            assert_eq!(r.install_baseline(stale).unwrap_err().0, "STALE_BASELINE");
        }
        for change_reference in [false, true] {
            let mut conflict = next.clone();
            if change_reference {
                conflict.reference.block.hash.push('a');
            } else {
                conflict.pools[0].reserve0 = "1180000".parse().unwrap();
            }
            assert_eq!(
                r.restore_owner_checkpoint(conflict).unwrap_err().0,
                "SNAPSHOT_CONTENT_CONFLICT"
            );
        }
        assert_eq!(r.last_reference(A).unwrap().as_ref(), Some(&old.reference));
        assert!(r.quote_view(A).is_err());
        assert!(r.quote_view(B).is_ok());
        if retry_same {
            r.install_baseline(next.clone()).unwrap();
        } else {
            next.reference.journal_seq += 1;
            r.restore_owner_checkpoint(next.clone()).unwrap();
        }
        assert_eq!(r.quote_view(A).unwrap().reference, next.reference);
        assert!(!old.is_valid());
        r.suspend(A);
        r.restore_owner_checkpoint(next.clone()).unwrap();
        assert!(r.quote_view(A).is_ok());
        r.apply(record("BLOCK_COMMIT", &next)).unwrap();
    }
}

#[test]
fn drained_banks_fence_older_funded_snapshots_even_without_a_committed_head() {
    for cold in [false, true] {
        let r = Replica::new(vec![(A.into(), "chain-parser-go".into(), 1)]);
        let old = if cold {
            None
        } else {
            r.install_baseline(snapshot(A)).unwrap();
            Some(r.quote_view(A).unwrap())
        };
        let mut drained = child(A);
        for pool in &mut drained.pools {
            pool.reserve0 = "0".parse().unwrap();
        }
        let result = if cold {
            r.install_baseline(drained.clone())
        } else {
            r.restore_owner_checkpoint(drained.clone())
        };
        assert_eq!(result.unwrap_err().0, "NO_QUOTE_CAPABLE_SCOPE");
        assert!(old.as_ref().is_none_or(|v| !v.is_valid()));
        assert_eq!(
            r.restore_owner_checkpoint(snapshot(A)).unwrap_err().0,
            "STALE_BASELINE"
        );
        assert_eq!(
            r.install_baseline(snapshot(A)).unwrap_err().0,
            "STALE_BASELINE"
        );
        assert_eq!(
            r.restore_owner_checkpoint(child(A)).unwrap_err().0,
            "SNAPSHOT_CONTENT_CONFLICT"
        );
        assert_eq!(r.quote_view(A).unwrap_err().0, "CHAIN_NOT_READY");
        assert_eq!(
            r.last_reference(A).unwrap().as_ref(),
            old.as_ref().map(|v| &v.reference)
        );
        let mut funded = child(A);
        funded.reference.journal_seq += 1;
        funded.reference.block.number_or_slot += 1;
        funded.reference.block.parent_hash = drained.reference.block.hash;
        funded.reference.block.hash = "refunded".into();
        r.restore_owner_checkpoint(funded.clone()).unwrap();
        assert_eq!(r.quote_view(A).unwrap().reference, funded.reference);
    }
}

#[test]
fn staging_a_reorg_keeps_the_barrier_visible_and_serializes_suspension() {
    let mut r = replica();
    let old = r.quote_view(A).unwrap();
    let mut s = snapshot(A);
    s.reference.canonical_epoch += 1;
    s.reference.journal_seq += 1;
    r.apply(record("REORG_BEGIN", &s)).unwrap();
    let barrier = s.reference.clone();
    s.reference.journal_seq += 1;
    s.reference.block.hash = "replacement".into();
    let (start, resume) = pause_build(&mut r);
    thread::scope(|scope| {
        let writer = scope.spawn(|| r.apply(record("REORG_COMMIT", &s)));
        start.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(!old.is_valid());
        assert_eq!(r.quote_view(A).unwrap_err().0, "CHAIN_NOT_READY");
        assert_eq!(r.last_reference(A).unwrap(), Some(barrier));
        assert!(r.reorg_pending(A).unwrap());
        assert!(r.quote_view(B).unwrap().is_valid());
        let suspend = scope.spawn(|| r.suspend(A));
        resume.send(()).unwrap();
        writer.join().unwrap().unwrap();
        suspend.join().unwrap();
    });
    assert!(!r.reorg_pending(A).unwrap());
    assert_eq!(r.last_reference(A).unwrap(), Some(s.reference));
    assert!(!r.diagnostic_view(A).unwrap().is_valid());
}
