use futures_util::{stream, StreamExt};
use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use tonic::{transport::Endpoint, Request};
use xone_config::ConfigSnapshot;
use xone_domain::{
    err,
    wire::{state_control_client::StateControlClient, StateChainRequest, StateScopeRequest},
    wire_conversion::{ref_from_proto, ref_to_proto},
    Result, SnapshotRef,
};
use xone_kafka_transport::{bootstrap_from_proto, Bootstrap};

use super::{scope_recovery::Outcome, Api};

pub(super) fn owner_endpoints(config: &ConfigSnapshot) -> Result<BTreeMap<String, Endpoint>> {
    let journal = &config.config.journal;
    if journal.state_control_sources.is_empty() {
        return Ok(BTreeMap::new());
    }
    let files = journal
        .source_tls
        .as_ref()
        .ok_or_else(|| err("STATE_CONTROL_TLS_REQUIRED"))?;
    let tls = files.grpc_client_config(&config.root)?;
    let timeout = Duration::from_millis(journal.request_timeout_ms);
    journal
        .state_control_sources
        .iter()
        .map(|(owner, address)| {
            let endpoint = Endpoint::from_shared(address.clone())
                .map_err(|_| err("STATE_CONTROL_ENDPOINT_INVALID"))?
                .connect_timeout(timeout)
                .timeout(timeout)
                .tls_config(tls.clone())
                .map_err(|_| err("STATE_CONTROL_TLS_INVALID"))?;
            Ok((owner.clone(), endpoint))
        })
        .collect()
}

impl Api {
    /// Only reads may race. Never broadcast or retry a scope change after
    /// an ambiguous transport failure. A matching generation alone is not
    /// sufficient to select the live writer of this precise journal cut.
    pub(super) async fn request_pool_scope(
        &self,
        anchor: &SnapshotRef,
        ids: &[String],
        deadline: Instant,
    ) -> Result<Outcome> {
        let journal = &self.config.config.journal;
        let expected = ref_to_proto(anchor)?;
        let chain = &anchor.block.chain_key;
        let remaining = || deadline.saturating_duration_since(Instant::now());
        let mut probes = stream::iter(self.owner_state_control.clone())
            .map(|(owner, endpoint)| {
                let expected = &expected;
                async move {
                    let token = journal.source_auth_tokens.get(&owner)?;
                    let auth = format!("Bearer {token}")
                        .parse::<tonic::metadata::AsciiMetadataValue>()
                        .ok()?;
                    let channel = endpoint.connect().await.ok()?;
                    let mut client = StateControlClient::new(channel)
                        .max_decoding_message_size(journal.max_payload_bytes.min(64 << 20));
                    let mut request = Request::new(StateChainRequest {
                        chain_key: chain.clone(),
                    });
                    request.metadata_mut().insert("authorization", auth.clone());
                    request.set_timeout(remaining());
                    let reply = client.get_watermark(request).await.ok()?.into_inner();
                    (reply.reference.as_ref() == Some(expected)).then_some((client, auth))
                }
            })
            .buffer_unordered(4);
        let (mut client, auth) = loop {
            if let Some(owner) = probes.next().await.ok_or_else(|| err("CHAIN_NOT_READY"))? {
                break owner;
            }
        };
        drop(probes);
        let current = self.replica.view(chain)?;
        self.check_view(&current)?;
        if current.reference != *anchor {
            return Err(err("QUOTE_STATE_CHANGED"));
        }
        drop(current);
        let budget_ms = remaining().as_millis() as u64;
        if budget_ms == 0 {
            return Err(err("BUDGET_EXHAUSTED"));
        }
        let mut request = Request::new(StateScopeRequest {
            chain_key: chain.clone(),
            pool_ids: ids.to_vec(),
            expected_online_generation: anchor.online_generation,
            expected_reference: Some(expected.clone()),
            budget_ms,
        });
        request.metadata_mut().insert("authorization", auth.clone());
        request.set_timeout(Duration::from_millis(budget_ms));
        let reply = match client.ensure_pool_scope(request).await {
            Ok(response) => response.into_inner(),
            Err(status)
                if status.code() == tonic::Code::Unavailable
                    && status.message() == "POOL_SCOPE_RETAINED" =>
            {
                // An explicit retain signal is advisory until the same owner
                // authenticates the exact original cut again.
                let mut check = Request::new(StateChainRequest {
                    chain_key: chain.clone(),
                });
                check.metadata_mut().insert("authorization", auth);
                check.set_timeout(remaining());
                let confirmed = client
                    .get_watermark(check)
                    .await
                    .map_err(|_| err("CHAIN_NOT_READY"))?
                    .into_inner();
                return if confirmed.reference == Some(expected) {
                    Ok(Outcome::Retained)
                } else {
                    Err(err("CHAIN_NOT_READY"))
                };
            }
            Err(_) => return Err(err("CHAIN_NOT_READY")),
        };
        if reply.accepted_reference != Some(expected) || reply.pool_ids != ids {
            return Err(err("CHAIN_NOT_READY"));
        }
        ref_from_proto(reply.reference.ok_or_else(|| err("CHAIN_NOT_READY"))?)
            .map(Outcome::Expanded)
            .map_err(|_| err("CHAIN_NOT_READY"))
    }

    pub(super) async fn state_control_checkpoint(
        &self,
        endpoint: &Endpoint,
        owner: &str,
        chain: &str,
    ) -> Result<Bootstrap> {
        let journal = &self.config.config.journal;
        let timeout = Duration::from_millis(journal.request_timeout_ms);
        let token = journal
            .source_auth_tokens
            .get(owner)
            .ok_or_else(|| err("STATE_CONTROL_AUTH_REQUIRED"))?;
        let auth = format!("Bearer {token}")
            .parse()
            .map_err(|_| err("STATE_CONTROL_AUTH_INVALID"))?;
        let mut request = Request::new(StateChainRequest {
            chain_key: chain.into(),
        });
        request.metadata_mut().insert("authorization", auth);
        request.set_timeout(timeout);
        tokio::time::timeout(timeout, async {
            let channel = endpoint
                .connect()
                .await
                .map_err(|_| err("STATE_CONTROL_NETWORK"))?;
            let response = StateControlClient::new(channel)
                .max_decoding_message_size(journal.max_payload_bytes.min(64 << 20))
                .get_checkpoint(request)
                .await
                .map_err(|status| {
                    err(&format!(
                        "STATE_CONTROL_CHECKPOINT_GRPC_{}",
                        status.code() as i32
                    ))
                })?;
            bootstrap_from_proto(response.into_inner())
        })
        .await
        .map_err(|_| err("STATE_CONTROL_DEADLINE"))?
    }
}
