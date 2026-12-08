use std::{collections::BTreeMap, time::Duration};
use tonic::{transport::Endpoint, Request};
use xone_config::ConfigSnapshot;
use xone_domain::{
    err,
    wire::{state_control_client::StateControlClient, StateChainRequest},
    Result,
};
use xone_kafka_transport::{bootstrap_from_proto, Bootstrap};

use super::Api;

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
                    err(&format!("STATE_CONTROL_CHECKPOINT_GRPC_{}", status.code() as i32))
                })?;
            bootstrap_from_proto(response.into_inner())
        })
        .await
        .map_err(|_| err("STATE_CONTROL_DEADLINE"))?
    }
}
