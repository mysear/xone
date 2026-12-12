use super::{
    failure, remote_checkpoint::ArchiveRecoveryReceipt, Api, Duration, HttpError, QuoteView,
};
use axum::{
    extract::{Path, State},
    http::{
        header::{AUTHORIZATION, CACHE_CONTROL},
        HeaderMap, StatusCode,
    },
    response::IntoResponse,
    routing::get,
    Json, Router,
};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use xone_domain::{err, Result, SnapshotRef};
use xone_kafka_transport::{
    consumer_checkpoint_at_with_connection, consumer_checkpoint_at_with_expected_topic_id,
    Bootstrap, Cursor, Reader,
};

pub(super) const PATH: &str = "/internal/chains/{chain}/peer-checkpoint";
const REPLICA_EVIDENCE_PATH: &str = "/internal/chains/{chain}/replica-evidence";
const ARCHIVE_RECOVERY_EVIDENCE_PATH: &str = "/internal/chains/{chain}/archive-recovery-evidence";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PeerCheckpoint {
    reference: SnapshotRef,
    cursor: Cursor,
}

pub(super) fn serve_on_public_api(api: &Api) -> bool {
    let config = &api.config.config;
    config.api.checkpoint_peer.is_none()
        && config.journal.transport == "kafka"
        && config.journal.kafka.security_protocol == "PLAINTEXT"
        && config.journal.kafka.allow_plaintext_development
}

pub(super) async fn development_checkpoint(
    State(api): State<Api>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<PeerCheckpoint>, HttpError> {
    if api.config.token.is_empty() || api.config.config.journal.transport != "kafka" {
        return Err(failure(err("CHECKPOINT_PEER_UNAVAILABLE")));
    }
    api.admit(&headers, crate::Bucket::Internal)?;
    api.local_peer_checkpoint(&chain).map(Json).map_err(failure)
}

#[derive(Clone)]
struct PrivatePeer {
    api: Api,
    token_hash: [u8; 32],
}

pub(super) fn private_handler(api: Api, token: &str) -> Router {
    let state = PrivatePeer {
        api,
        token_hash: Sha256::digest(token.as_bytes()).into(),
    };
    Router::new()
        .route(
            PATH,
            get(private_checkpoint).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route(
            REPLICA_EVIDENCE_PATH,
            get(private_replica_evidence).head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .route(
            ARCHIVE_RECOVERY_EVIDENCE_PATH,
            get(private_archive_recovery_evidence)
                .head(|| async { StatusCode::METHOD_NOT_ALLOWED }),
        )
        .with_state(state)
}

fn admit_peer(headers: &HeaderMap, peer: &PrivatePeer) -> std::result::Result<(), HttpError> {
    let credentials = headers.get_all(AUTHORIZATION);
    let mut provided = credentials.iter();
    let token = provided
        .next()
        .and_then(|header| header.as_bytes().strip_prefix(b"Bearer "))
        .filter(|token| !token.is_empty() && provided.next().is_none())
        .ok_or_else(|| failure(err("UNAUTHORIZED")))?;
    let digest: [u8; 32] = Sha256::digest(token).into();
    if !bool::from(digest.ct_eq(&peer.token_hash)) {
        return Err(failure(err("UNAUTHORIZED")));
    }
    peer.api.charge(crate::Admission::Admin, crate::Bucket::Peer)
}

async fn private_checkpoint(
    State(peer): State<PrivatePeer>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<PeerCheckpoint>, HttpError> {
    admit_peer(&headers, &peer)?;
    peer.api
        .local_peer_checkpoint(&chain)
        .map(Json)
        .map_err(failure)
}

async fn private_replica_evidence(
    State(peer): State<PrivatePeer>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<Value>, HttpError> {
    admit_peer(&headers, &peer)?;
    let unavailable = || failure(err("CHAIN_NOT_READY"));
    let (view, cursor, topic_id) = peer
        .api
        .local_peer_view(&chain)
        .map_err(|_| unavailable())?;
    let config = &peer.api.config;
    let journal = &config.config.journal;
    if journal.transport != "kafka"
        || journal.kafka.topics.get(&chain) != Some(&cursor.topic)
        || cursor.partition != 0
        || cursor.offset < 1
    {
        return Err(unavailable());
    }
    let mut evidence = json!({
        "version": 1,
        "chain_key": chain,
        "ready": true,
        "readiness_scope": "LOCAL_QUOTE_SCOPE",
        "config": {"release": config.release, "public_hash": config.public_hash, "economic_hash": config.economic_hash},
        "reference": view.reference,
        "cursor": cursor,
        "quote_view_id": view.view_id,
        "graph_version": view.graph_version,
        "scope_pool_count": view.pools.len(),
        "history_gaps": view.history_gaps,
    });
    if let Some(archive) = &view.history_gap_archive {
        evidence["history_gap_archive"] = json!(archive);
    }
    if let Some(id) = topic_id {
        evidence["version"] = json!(2);
        evidence["topic_id"] = json!(id);
    }
    Ok(Json(evidence))
}

async fn private_archive_recovery_evidence(
    State(peer): State<PrivatePeer>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<impl IntoResponse, HttpError> {
    admit_peer(&headers, &peer)?;
    let receipt = peer
        .api
        .local_archive_recovery_receipt(&chain)
        .map_err(|_| failure(err("ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE")))?;
    #[derive(Serialize)]
    struct Response {
        version: u32,
        scope: &'static str,
        chain_key: String,
        config: Value,
        #[serde(flatten)]
        receipt: ArchiveRecoveryReceipt,
    }
    let config = &peer.api.config;
    let response = Response {
        version: receipt.version(),
        scope: "ROUTER_ARCHIVE_RECOVERY",
        chain_key: chain,
        config: json!({"release": config.release, "public_hash": config.public_hash, "economic_hash": config.economic_hash}),
        receipt,
    };
    Ok(([(CACHE_CONTROL, "no-store")], Json(response)))
}

impl Api {
    fn local_peer_checkpoint(&self, chain: &str) -> Result<PeerCheckpoint> {
        let (view, cursor, _) = self.local_peer_view(chain)?;
        Ok(PeerCheckpoint {
            reference: view.reference.clone(),
            cursor,
        })
    }

    fn local_peer_view(&self, chain: &str) -> Result<(Arc<QuoteView>, Cursor, Option<String>)> {
        let applied = self
            .applied_cursors
            .lock()
            .map_err(|_| err("CURSOR_LOCK"))?;
        let (reference, cursor) = applied
            .get(chain)
            .ok_or_else(|| err("CHECKPOINT_PEER_UNAVAILABLE"))?;
        let view = self.confirmed_applied_view(chain, reference)?;
        Ok((view, cursor.clone(), self.kafka_topic_id(chain)?))
    }

    fn confirmed_applied_view(
        &self,
        chain: &str,
        reference: &SnapshotRef,
    ) -> Result<Arc<QuoteView>> {
        let view = self.replica.view(chain)?;
        self.check_view(&view)?;
        // Kafka can install a new view before acquiring the cursor lock. Read
        // the active view again while the matched cursor is still pinned.
        if reference != &view.reference || !Arc::ptr_eq(&view, &self.replica.view(chain)?) {
            return Err(err("CHECKPOINT_PEER_UNAVAILABLE"));
        }
        Ok(view)
    }

    fn local_archive_recovery_receipt(&self, chain: &str) -> Result<ArchiveRecoveryReceipt> {
        let unavailable = || err("ARCHIVE_RECOVERY_EVIDENCE_UNAVAILABLE");
        let applied = self.applied_cursors.lock().map_err(|_| unavailable())?;
        let (reference, cursor) = applied.get(chain).ok_or_else(unavailable)?;
        let journal = &self.config.config.journal;
        if journal.transport != "kafka"
            || journal.kafka.topics.get(chain) != Some(&cursor.topic)
            || cursor.partition != 0
            || cursor.offset < 1
        {
            return Err(unavailable());
        }
        let topic_id = self.kafka_topic_id(chain)?.ok_or_else(unavailable)?;
        let state = self.chain_sync.get(chain).ok_or_else(unavailable)?;
        let archive = state.archive_recovery.lock().map_err(|_| unavailable())?;
        let receipt = archive.as_ref().ok_or_else(unavailable)?;
        if !receipt.applies_to(reference, cursor, &topic_id) {
            return Err(unavailable());
        }
        // Keep the cursor and receipt pinned until the active view has been
        // checked, including its barrier, authorization and freshness fences.
        self.confirmed_applied_view(chain, reference)?;
        Ok(receipt.clone())
    }

    pub(super) async fn restore_peer_checkpoint(&self, chain: &str) -> Result<()> {
        const MAX_IN_FLIGHT_PEERS: usize = 8;
        // Poll the complete recovery attempts here. Dropping the losers keeps
        // their background Kafka reads from installing a competing checkpoint.
        let mut attempts = stream::iter(self.config.config.journal.checkpoint_peer_urls.clone())
            .map(|source| {
                let api = self.clone();
                let chain = chain.to_owned();
                async move {
                    let path = format!("{source}/internal/chains/{chain}/peer-checkpoint");
                    let raw = api
                        .fetch_raw_limited(super::StateEndpoint::Peer(&source), &path, 65536)
                        .await?;
                    let candidate = serde_json::from_slice::<PeerCheckpoint>(&raw)
                        .map_err(|_| err("CHECKPOINT_PEER_RESPONSE_INVALID"))?;
                    let (boot, reader) = api.attest_peer_checkpoint(&chain, candidate).await?;
                    api.activate_recovery(&chain, boot, reader, "PEER_CHECKPOINT_AND_KAFKA", None)
                }
            })
            .buffer_unordered(MAX_IN_FLIGHT_PEERS);
        while let Some(result) = attempts.next().await {
            match result {
                Ok(()) => return Ok(()),
                Err(error) => self.logger.event(
                    "debug",
                    "peer_checkpoint_unavailable",
                    serde_json::json!({"chain_key":chain,"error_code":error.0}),
                ),
            }
        }
        Err(err("CHECKPOINT_PEER_UNAVAILABLE"))
    }

    async fn attest_peer_checkpoint(
        &self,
        chain: &str,
        candidate: PeerCheckpoint,
    ) -> Result<(Bootstrap, Reader)> {
        let cfg = self.config.clone();
        let journal = &cfg.config.journal;
        let owner = cfg
            .config
            .chains
            .iter()
            .find(|c| c.key == chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let block = &candidate.reference.block;
        if block.chain_key != chain
            || candidate.reference.owner_service != owner.owner_service
            || candidate.reference.owner_assignment_version != owner.assignment_version
            || journal.kafka.topics.get(chain) != Some(&candidate.cursor.topic)
            || candidate.cursor.partition != 0
            || candidate.cursor.offset < 1
            || !self.baseline_is_fresh(chain, block.timestamp_ms, xone_observability::now_ms())
        {
            return Err(err("CHECKPOINT_PEER_IDENTITY"));
        }
        let chain = chain.to_owned();
        let expected_topic_id = self.kafka_topic_id(&chain)?;
        tokio::task::spawn_blocking(move || {
            let journal = &cfg.config.journal;
            let timeout = Duration::from_millis(journal.request_timeout_ms);
            let deadline = super::Instant::now() + timeout;
            let reader = super::open_kafka_reader(
                &cfg,
                &chain,
                &candidate.cursor,
                &candidate.reference,
                expected_topic_id.as_deref(),
                timeout,
            )?;
            let connection = journal.kafka.connection(&cfg.root)?;
            let remaining = super::kafka_recovery_remaining(deadline)?;
            let unit = if let Some(id) = reader.topic_id() {
                consumer_checkpoint_at_with_expected_topic_id(
                    &connection,
                    &candidate.cursor,
                    journal.max_payload_bytes,
                    journal.kafka.max_tail_records,
                    remaining,
                    id,
                )?
            } else {
                consumer_checkpoint_at_with_connection(
                    &connection,
                    &candidate.cursor,
                    journal.max_payload_bytes,
                    journal.kafka.max_tail_records,
                    remaining,
                )?
            };
            if unit.snapshot.reference != candidate.reference
                || !matches!(
                    unit.kind.as_str(),
                    "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT"
                )
            {
                return Err(err("CHECKPOINT_PEER_UNATTESTED"));
            }
            let boot = Bootstrap {
                snapshot: unit.snapshot,
                cursor: candidate.cursor,
            };
            super::align_kafka_reader(
                &cfg,
                &chain,
                boot,
                reader,
                deadline,
                journal.kafka.max_tail_records,
            )
        })
        .await
        .map_err(|_| err("KAFKA_READER_TASK"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::{to_bytes, Body},
        http::{Method, Request},
    };
    use tower::ServiceExt;
    use xone_domain::{Gap, Snapshot};

    async fn status(routes: Router, method: Method, path: &str, tokens: &[&str]) -> StatusCode {
        let mut request = Request::builder().method(method).uri(path);
        for token in tokens {
            request = request.header(AUTHORIZATION, *token);
        }
        routes
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap()
            .status()
    }

    #[tokio::test]
    async fn private_peer_quota_is_shared_after_auth_and_isolated_from_public_traffic() {
        let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        config.config.api.requests_per_minute = 1;
        let auth = format!("Bearer {}", config.token);
        let api = Api::new(config).unwrap();
        let peer = private_handler(api.clone(), "router-peer-checkpoint-test-token");
        let peer_auth = "Bearer router-peer-checkpoint-test-token";
        let path = "/internal/chains/evm:31337/peer-checkpoint";
        assert_eq!(status(peer.clone(), Method::GET, path, &[]).await, StatusCode::UNAUTHORIZED);
        let start = crate::now_ms();
        assert_eq!(status(peer.clone(), Method::GET, path, &[peer_auth]).await, StatusCode::SERVICE_UNAVAILABLE);
        for route in [REPLICA_EVIDENCE_PATH, ARCHIVE_RECOVERY_EVIDENCE_PATH] {
            let url = route.replace("{chain}", "evm:31337");
            let mut result = status(peer.clone(), Method::GET, &url, &[peer_auth]).await;
            if result == StatusCode::SERVICE_UNAVAILABLE {
                assert_ne!(start / crate::RATE_WINDOW_MS, crate::now_ms() / crate::RATE_WINDOW_MS);
                result = status(peer.clone(), Method::GET, &url, &[peer_auth]).await;
            }
            assert_eq!(result, StatusCode::TOO_MANY_REQUESTS);
        }
        assert_eq!(status(api.handler(), Method::GET, "/internal/config", &[&auth]).await, StatusCode::OK);
        assert_eq!(status(api.handler(), Method::POST, "/v1/quote", &[&auth]).await, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn checkpoint_route_is_private_and_uses_only_its_own_bearer() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let mut api = Api::new(config).unwrap();
        const PEER_TOKEN: &str = "router-peer-checkpoint-test-token";
        const PUBLIC_TOKEN: &str = "router-public-test-token";
        const PATH: &str = "/internal/chains/evm:31337/peer-checkpoint";
        const EVIDENCE: &str = "/internal/chains/evm:31337/replica-evidence";
        const ARCHIVE: &str = "/internal/chains/evm:31337/archive-recovery-evidence";
        let auth = format!("Bearer {PEER_TOKEN}");
        let public_auth = format!("Bearer {PUBLIC_TOKEN}");
        // Test route selection and handler isolation without opening a real broker.
        let cfg = Arc::make_mut(&mut api.config);
        cfg.token = PUBLIC_TOKEN.into();
        cfg.config.journal.transport = "kafka".into();
        assert_eq!(
            status(api.handler(), Method::GET, PATH, &[]).await,
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            status(api.handler(), Method::GET, EVIDENCE, &[&auth]).await,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            status(api.handler(), Method::GET, ARCHIVE, &[&auth]).await,
            StatusCode::NOT_FOUND
        );
        let cfg = Arc::make_mut(&mut api.config);
        cfg.config.journal.kafka.security_protocol = "SSL".into();
        cfg.config.journal.kafka.allow_plaintext_development = false;
        assert_eq!(
            status(api.handler(), Method::GET, PATH, &[&public_auth]).await,
            StatusCode::NOT_FOUND
        );
        let cfg = Arc::make_mut(&mut api.config);
        cfg.config.journal.kafka.security_protocol = "PLAINTEXT".into();
        cfg.config.journal.kafka.allow_plaintext_development = true;
        cfg.config.api.checkpoint_peer = Some(xone_config::CheckpointPeerListener {
            listen: "127.0.0.1:8093".into(),
            tls: xone_config::TlsFiles {
                ca_file: "ca.pem".into(),
                cert_file: "server.pem".into(),
                key_file: "server.key".into(),
            },
            auth_token: PEER_TOKEN.into(),
        });
        assert_eq!(
            status(api.handler(), Method::GET, PATH, &[&public_auth]).await,
            StatusCode::NOT_FOUND
        );

        let private = private_handler(api, PEER_TOKEN);
        for route in [PATH, EVIDENCE, ARCHIVE] {
            for rejected in [
                vec![],
                vec![public_auth.as_str()],
                vec![auth.as_str(), auth.as_str()],
            ] {
                assert_eq!(
                    status(private.clone(), Method::GET, route, &rejected).await,
                    StatusCode::UNAUTHORIZED
                );
            }
            assert_eq!(
                status(private.clone(), Method::GET, route, &[&auth]).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
            for method in [Method::HEAD, Method::POST] {
                assert_eq!(
                    status(private.clone(), method, route, &[&auth]).await,
                    StatusCode::METHOD_NOT_ALLOWED
                );
            }
        }
        assert_eq!(
            status(private, Method::GET, "/internal/config", &[&auth]).await,
            StatusCode::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn replica_evidence_requires_the_exact_active_view_and_its_committed_cursor() {
        const CHAIN: &str = "evm:31337";
        const ROUTE: &str = "/internal/chains/evm:31337/replica-evidence";
        const TOKEN: &str = "router-replica-evidence-test-token";
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let mut api = Api::new(config).unwrap();
        let journal = &mut Arc::make_mut(&mut api.config).config.journal;
        journal.transport = "kafka".into();
        let cursor = Cursor {
            topic: "test.replica-evidence".into(),
            partition: 0,
            offset: 44,
        };
        journal
            .kafka
            .topics
            .insert(CHAIN.into(), cursor.topic.clone());
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.reference.block.timestamp_ms = xone_observability::now_ms();
        snapshot.history_gaps = vec![Gap {
            from: 1,
            to: 2,
            reason: "test-gap".into(),
        }];
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let reference = snapshot.reference;
        let mut wrong_ref = reference.clone();
        wrong_ref.journal_seq += 1;
        api.applied_cursors
            .lock()
            .unwrap()
            .insert(CHAIN.into(), (wrong_ref, cursor.clone()));
        let private = private_handler(api.clone(), TOKEN);
        let auth = format!("Bearer {TOKEN}");
        assert_eq!(
            status(private.clone(), Method::GET, ROUTE, &[&auth]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let wrong_cursor = Cursor {
            partition: 1,
            ..cursor.clone()
        };
        api.applied_cursors
            .lock()
            .unwrap()
            .insert(CHAIN.into(), (reference.clone(), wrong_cursor));
        assert_eq!(
            status(private.clone(), Method::GET, ROUTE, &[&auth]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        api.applied_cursors
            .lock()
            .unwrap()
            .insert(CHAIN.into(), (reference.clone(), cursor.clone()));
        let view = api.replica.view(CHAIN).unwrap();
        let response = private
            .clone()
            .oneshot(
                Request::get(ROUTE)
                    .header(AUTHORIZATION, &auth)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let actual: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 64 << 10).await.unwrap())
                .unwrap();
        assert_eq!(
            actual,
            json!({
                "version": 1, "chain_key": CHAIN, "ready": true, "readiness_scope": "LOCAL_QUOTE_SCOPE",
                "config": {"release": api.config.release, "public_hash": api.config.public_hash,
                    "economic_hash": api.config.economic_hash},
                "reference": reference, "cursor": cursor, "quote_view_id": view.view_id,
                "graph_version": view.graph_version, "scope_pool_count": view.pools.len(), "history_gaps": snapshot.history_gaps,
            })
        );
        let _barrier = api.fence_journal_batch(CHAIN, ["REORG_BEGIN"].into_iter());
        assert_eq!(
            status(private.clone(), Method::GET, ROUTE, &[&auth]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(_barrier);
        api.replica.suspend(CHAIN);
        assert_eq!(
            status(private, Method::GET, ROUTE, &[&auth]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
    }
}
