//! Loopback driver for Arbitrum contention and baseline refresh replays.
//! Quotes, admission, workers and fees run normally.
use super::{arbitrum_fixture, LocalSimulation};
use axum::{extract::Path, http::StatusCode, routing::post};
use futures_util::{future::BoxFuture, FutureExt};
use std::{
    env,
    future::IntoFuture,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::{AcquireError, Notify, OwnedSemaphorePermit, Semaphore};
use xone_domain::{hash, Record, Snapshot};

fn journal_record(kind: &str, snapshot: Snapshot) -> Record {
    Record {
        kind: kind.into(),
        record_id: hash(&snapshot.reference).unwrap(),
        payload_hash: hash(&snapshot.pools).unwrap(),
        reference: snapshot.reference,
        pools: snapshot.pools,
        normalized_facts: None,
    }
}

enum Gate {
    Idle,
    Queued(BoxFuture<'static, Result<OwnedSemaphorePermit, AcquireError>>),
    Held(OwnedSemaphorePermit),
}

impl Gate {
    fn apply(&mut self, action: &str, permits: Arc<Semaphore>, shutdown: &Notify) -> StatusCode {
        match (action, &mut *self) {
            ("arm", Self::Idle) => {
                // The fee RPC is still holding the single permit. Poll exactly
                // once now so the FIFO waiter precedes the next try_acquire.
                let mut wait = permits.acquire_owned().boxed();
                if wait.as_mut().now_or_never().is_some() {
                    return StatusCode::CONFLICT;
                }
                *self = Self::Queued(wait);
            }
            ("held", Self::Queued(wait)) => {
                let Some(Ok(permit)) = wait.as_mut().now_or_never() else {
                    return StatusCode::CONFLICT;
                };
                *self = Self::Held(permit);
            }
            ("release", Self::Held(permit)) if permit.num_permits() == 1 => {
                *self = Self::Idle;
            }
            ("shutdown", Self::Idle) => shutdown.notify_one(),
            _ => return StatusCode::CONFLICT,
        }
        StatusCode::NO_CONTENT
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the Arbitrum busy or refresh fixture and example worker"]
async fn serve() {
    let dir = PathBuf::from(env::var_os("XONE_ARB_BUSY_DIR").expect("fixture directory"));
    let worker = PathBuf::from(env::var_os("XONE_ARB_BUSY_WORKER").expect("example binary"))
        .canonicalize()
        .unwrap();
    let (config, snapshot) = arbitrum_fixture::load(&dir, None);
    let reorg_state = env::var("XONE_ARB_REORG_STATE").ok().as_deref() == Some("1");
    assert_eq!(config.config.simulation.concurrency, 1);
    let mut api = crate::Api::new(config).unwrap();
    let backend = Arc::get_mut(api.local_simulation.as_mut().unwrap()).unwrap();
    backend.set_test_worker(worker);
    let permits = backend.permits.clone();
    assert_eq!(permits.available_permits(), 1);
    let next = dir.join("next");
    let mut begin = None;
    let child = if next.is_dir() {
        let (config, mut child) = arbitrum_fixture::load(&next, None);
        let parent = &snapshot.reference;
        assert_eq!(child.reference.scope_hash, parent.scope_hash);
        if child.reference.block.number_or_slot == parent.block.number_or_slot {
            assert_eq!(child.reference.block.parent_hash, parent.block.parent_hash);
            assert_ne!(child.reference.block.hash, parent.block.hash);
            if reorg_state {
                // The fixture explicitly opts into a state-changing fork. Pool
                // identities and static adapter fields must remain stable, and
                // exactly the 500 tier is allowed to carry new V3 state.
                assert_eq!(child.pools.len(), snapshot.pools.len());
                let mut changed = 0;
                for old in &snapshot.pools {
                    let new = child
                        .pools
                        .iter()
                        .find(|pool| pool.pool_id == old.pool_id)
                        .expect("reorg-state pool identity");
                    assert_eq!(new.fee_numerator, old.fee_numerator);
                    assert_eq!(new.fee_denominator, old.fee_denominator);
                    assert_eq!(new.adapter_version, old.adapter_version);
                    assert_eq!(new.token0, old.token0);
                    assert_eq!(new.token1, old.token1);
                    assert_eq!(new.protocol, old.protocol);
                    assert_eq!(new.token_behavior, old.token_behavior);
                    if new != old {
                        changed += 1;
                        assert_eq!(old.fee_numerator, 500);
                    }
                }
                assert_eq!(changed, 1, "reorg-state must change exactly one pool");
            } else {
                assert_eq!(child.pools, snapshot.pools);
            }
            let mut barrier = snapshot.clone();
            barrier.reference.journal_seq += 1;
            barrier.reference.canonical_epoch += 1;
            child.reference.canonical_epoch = barrier.reference.canonical_epoch;
            child.reference.journal_seq = barrier.reference.journal_seq + 1;
            begin = Some(journal_record("REORG_BEGIN", barrier));
        } else {
            assert_eq!(child.reference.block.parent_hash, parent.block.hash);
            assert_eq!(
                child.reference.block.number_or_slot,
                parent.block.number_or_slot + 1
            );
            child.reference.journal_seq = parent.journal_seq + 1;
            child.reference.online_generation = parent.online_generation + 1;
        }
        let mut fixture = LocalSimulation::load_file(
            &config,
            &config.config.simulation.state_file,
            None,
            &backend.worker_path,
            &backend.worker_sha256,
        )
        .unwrap();
        assert!(fixture.matches_snapshot(
            &child.reference,
            &backend.fixture().state_anchor.genesis_hash
        ));
        Arc::get_mut(&mut fixture).unwrap().permits = permits.clone();
        api.refresh_fixture = Some((child.reference.clone(), fixture));
        Some(child)
    } else {
        None
    };
    api.replica.install_baseline(snapshot).unwrap();

    let replica = api.replica.clone();
    let reorg = begin.is_some();
    let gate = Arc::new(Mutex::new((Gate::Idle, child, begin)));
    let shutdown = Arc::new(Notify::new());
    let stop = shutdown.clone();
    let app = api.handler().route(
        "/test/{action}",
        post(move |Path(action): Path<String>| async move {
            let mut control = gate.lock().unwrap();
            let (gate, child, begin) = &mut *control;
            if reorg && action == "begin" && permits.available_permits() == 0 {
                let Some(record) = begin.take() else {
                    return StatusCode::CONFLICT;
                };
                let chain = record.reference.block.chain_key.clone();
                let old = replica.view(&chain).unwrap();
                replica.apply(record).unwrap();
                assert!(!old.is_valid());
                assert!(replica.view(&chain).is_err());
                return StatusCode::NO_CONTENT;
            }
            if reorg && action == "commit" && begin.is_none() && permits.available_permits() == 1 {
                let Some(next) = child.take() else {
                    return StatusCode::CONFLICT;
                };
                replica.apply(journal_record("REORG_COMMIT", next)).unwrap();
                return StatusCode::NO_CONTENT;
            }
            if !reorg && action == "refresh" {
                // The parent fee RPC holds the permit until this POST returns.
                // Invalidate that view once, without changing the request or cache.
                if !matches!(gate, Gate::Idle) || permits.available_permits() != 0 {
                    return StatusCode::CONFLICT;
                }
                let Some(child) = child.take() else {
                    return StatusCode::CONFLICT;
                };
                replica.install_baseline(child).unwrap();
                return StatusCode::NO_CONTENT;
            }
            gate.apply(&action, permits, &stop)
        }),
    );
    let listener = arbitrum_fixture::listen(&dir).await;
    let server = axum::serve(listener, app)
        .with_graceful_shutdown(async move { shutdown.notified().await })
        .into_future();
    tokio::time::timeout(Duration::from_secs(900), server)
        .await
        .expect("contention replay did not shut down")
        .unwrap();
}
