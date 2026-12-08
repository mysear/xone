use super::{failure, Api, Duration, HttpError};
use axum::{
    extract::{Path, State},
    http::{header::AUTHORIZATION, HeaderMap, StatusCode},
    routing::get,
    Json, Router,
};
use futures_util::{stream, StreamExt};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use xone_domain::{err, Result, SnapshotRef};
use xone_kafka_transport::{Bootstrap, Cursor};

pub(super) const PATH: &str = "/internal/chains/{chain}/peer-checkpoint";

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
    api.authorize(&headers).map_err(failure)?;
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
        .with_state(state)
}

async fn private_checkpoint(
    State(peer): State<PrivatePeer>,
    headers: HeaderMap,
    Path(chain): Path<String>,
) -> std::result::Result<Json<PeerCheckpoint>, HttpError> {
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
    peer.api
        .local_peer_checkpoint(&chain)
        .map(Json)
        .map_err(failure)
}

impl Api {
    fn local_peer_checkpoint(&self, chain: &str) -> Result<PeerCheckpoint> {
        let (reference, cursor) = self
            .applied_cursors
            .lock()
            .map_err(|_| err("CURSOR_LOCK"))?
            .get(chain)
            .cloned()
            .ok_or_else(|| err("CHECKPOINT_PEER_UNAVAILABLE"))?;
        let view = self.replica.view(chain)?;
        self.check_view(&view)?;
        if reference != view.reference {
            return Err(err("CHECKPOINT_PEER_UNAVAILABLE"));
        }
        Ok(PeerCheckpoint { reference, cursor })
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
                    let boot = api.attest_peer_checkpoint(&chain, candidate).await?;
                    api.restore_kafka_checkpoint(&chain, boot, "PEER_CHECKPOINT_AND_KAFKA")
                        .await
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
    ) -> Result<Bootstrap> {
        let cfg = self.config.clone();
        let journal = &cfg.config.journal;
        let owner = cfg
            .config
            .chains
            .iter()
            .find(|c| c.key == chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let block = &candidate.reference.block;
        let now = xone_observability::now_ms();
        if block.chain_key != chain
            || candidate.reference.owner_service != owner.owner_service
            || candidate.reference.owner_assignment_version != owner.assignment_version
            || journal.kafka.topics.get(chain) != Some(&candidate.cursor.topic)
            || candidate.cursor.partition != 0
            || candidate.cursor.offset < 1
            || block.timestamp_ms > now.saturating_add(30_000)
            || now.saturating_sub(block.timestamp_ms) > cfg.config.startup.max_baseline_age_ms
        {
            return Err(err("CHECKPOINT_PEER_IDENTITY"));
        }
        tokio::task::spawn_blocking(move || {
            let journal = &cfg.config.journal;
            let unit = xone_kafka_transport::consumer_checkpoint_at_with_connection(
                &journal.kafka.connection(&cfg.root)?,
                &candidate.cursor,
                journal.max_payload_bytes,
                journal.kafka.max_tail_records,
                Duration::from_millis(journal.request_timeout_ms),
            )?;
            if unit.snapshot.reference != candidate.reference
                || !matches!(
                    unit.kind.as_str(),
                    "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT"
                )
            {
                return Err(err("CHECKPOINT_PEER_UNATTESTED"));
            }
            Ok(Bootstrap {
                snapshot: unit.snapshot,
                cursor: candidate.cursor,
            })
        })
        .await
        .map_err(|_| err("KAFKA_READER_TASK"))?
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{
        body::Body,
        http::{Method, Request},
    };
    use std::sync::Arc;
    use tower::ServiceExt;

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
    async fn checkpoint_route_is_private_and_uses_only_its_own_bearer() {
        let config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let mut api = Api::new(config).unwrap();
        const PEER_TOKEN: &str = "router-peer-checkpoint-test-token";
        const PUBLIC_TOKEN: &str = "router-public-test-token";
        const PATH: &str = "/internal/chains/evm:31337/peer-checkpoint";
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
        for rejected in [
            vec![],
            vec![public_auth.as_str()],
            vec![auth.as_str(), auth.as_str()],
        ] {
            assert_eq!(
                status(private.clone(), Method::GET, PATH, &rejected).await,
                StatusCode::UNAUTHORIZED
            );
        }
        assert_eq!(
            status(private.clone(), Method::GET, PATH, &[&auth]).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        for method in [Method::HEAD, Method::POST] {
            assert_eq!(
                status(private.clone(), method, PATH, &[&auth]).await,
                StatusCode::METHOD_NOT_ALLOWED
            );
        }
        assert_eq!(
            status(private, Method::GET, "/internal/config", &[&auth]).await,
            StatusCode::NOT_FOUND
        );
    }
}
