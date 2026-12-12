//! Loopback driver for the Arbitrum contention replay. Only the competing
//! permit holder is synthetic. Quotes, admission, workers and fees run normally.
use super::{arbitrum_fixture, executable_sha256};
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
#[ignore = "requires the Arbitrum busy fixture and example worker"]
async fn serve() {
    let dir = PathBuf::from(env::var_os("XONE_ARB_BUSY_DIR").expect("fixture directory"));
    let worker = PathBuf::from(env::var_os("XONE_ARB_BUSY_WORKER").expect("example binary"))
        .canonicalize()
        .unwrap();
    let (config, snapshot) = arbitrum_fixture::load(&dir, None);
    assert_eq!(config.config.simulation.concurrency, 1);
    let mut api = crate::Api::new(config).unwrap();
    let backend = Arc::get_mut(api.local_simulation.as_mut().unwrap()).unwrap();
    backend.worker_sha256 = executable_sha256(&worker).unwrap();
    backend.worker_path = worker;
    let permits = backend.permits.clone();
    assert_eq!(permits.available_permits(), 1);
    api.replica.install_baseline(snapshot).unwrap();

    let gate = Arc::new(Mutex::new(Gate::Idle));
    let shutdown = Arc::new(Notify::new());
    let stop = shutdown.clone();
    let app = api.handler().route(
        "/test/{action}",
        post(move |Path(action): Path<String>| async move {
            gate.lock().unwrap().apply(&action, permits, &stop)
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
