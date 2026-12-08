//! Read a current owner-qualified catalogue, download only configured immutable
//! objects, and re-attest the same catalogue before handing state to recovery.
use super::{Api, Duration};
use std::time::{SystemTime, UNIX_EPOCH};
use xone_domain::{err, Result, SnapshotRef};
use xone_kafka_transport::{
    checkpoint::{
        self, recovery_compatible, recovery_target, RecoveryCatalog, RemotePublication as Catalog,
    },
    Bootstrap, Cursor, Reader,
};

pub(super) struct ArchiveRecoveryAttempt {
    manifest_sha256: String,
    payload_sha256: String,
    checkpoint_reference: SnapshotRef,
    checkpoint_cursor: Cursor,
    started_unix_ns: u64,
}

#[derive(Clone, serde::Serialize)]
pub(super) struct ArchiveRecoveryReceipt {
    manifest_sha256: String,
    payload_sha256: String,
    checkpoint_reference: SnapshotRef,
    checkpoint_cursor: Cursor,
    activated_reference: SnapshotRef,
    activated_cursor: Cursor,
    topic_id: String,
    recovery_unix_ns: [u64; 2],
}

fn unix_ns() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()?
        .as_nanos()
        .try_into()
        .ok()
}

impl ArchiveRecoveryAttempt {
    pub(super) fn installed(
        self,
        reference: &SnapshotRef,
        cursor: &Cursor,
        topic_id: Option<&str>,
    ) -> Option<ArchiveRecoveryReceipt> {
        let finished_unix_ns = unix_ns()?;
        if finished_unix_ns <= self.started_unix_ns {
            return None;
        }
        Some(ArchiveRecoveryReceipt {
            manifest_sha256: self.manifest_sha256,
            payload_sha256: self.payload_sha256,
            checkpoint_reference: self.checkpoint_reference,
            checkpoint_cursor: self.checkpoint_cursor,
            activated_reference: reference.clone(),
            activated_cursor: cursor.clone(),
            topic_id: topic_id?.into(),
            recovery_unix_ns: [self.started_unix_ns, finished_unix_ns],
        })
    }
}

impl ArchiveRecoveryReceipt {
    pub(super) fn applies_to(
        &self,
        reference: &SnapshotRef,
        cursor: &Cursor,
        topic_id: &str,
    ) -> bool {
        if self.topic_id != topic_id
            || self.activated_cursor.topic != cursor.topic
            || self.activated_cursor.partition != cursor.partition
            || !checkpoint::same_era(&self.activated_reference, reference)
        {
            return false;
        }
        if self.activated_reference.journal_seq == reference.journal_seq {
            return &self.activated_reference == reference && &self.activated_cursor == cursor;
        }
        reference.journal_seq > self.activated_reference.journal_seq
            && reference.block.number_or_slot > self.activated_reference.block.number_or_slot
            && cursor.offset > self.activated_cursor.offset
    }
}

async fn download(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    limit: usize,
) -> Result<Vec<u8>> {
    let request = client.get(url);
    let request = if let Some(token) = token.filter(|t| !t.is_empty()) {
        request.bearer_auth(token)
    } else {
        request
    };
    let mut response = request
        .send()
        .await
        .map_err(|_| err("CHECKPOINT_DOWNLOAD_NETWORK"))?;
    if response.status() != reqwest::StatusCode::OK
        || response.headers().contains_key("content-encoding")
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return Err(err("CHECKPOINT_DOWNLOAD_STATUS_OR_LIMIT"));
    }
    let mut result = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| err("CHECKPOINT_DOWNLOAD_NETWORK"))?
    {
        if result.len().saturating_add(chunk.len()) > limit {
            return Err(err("CHECKPOINT_DOWNLOAD_LIMIT"));
        }
        result.extend_from_slice(&chunk);
    }
    Ok(result)
}
impl Api {
    async fn checkpoint_catalog(&self, source: &str, chain: &str) -> Result<Catalog> {
        let raw = self
            .fetch_raw_limited(
                super::StateEndpoint::Owner(source),
                &format!("{source}/internal/chains/{chain}/checkpoint-catalog"),
                65536,
            )
            .await?;
        serde_json::from_slice(&raw).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))
    }
    async fn download_checkpoint(
        &self,
        catalog: &Catalog,
        chain: &str,
        timeout: Duration,
    ) -> Result<Bootstrap> {
        let store = self
            .config
            .config
            .journal
            .checkpoint_store
            .as_ref()
            .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?;
        store.validate()?;
        let raw =
            serde_json::to_vec(&catalog.manifest).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))?;
        let maximum = self.config.config.journal.max_payload_bytes;
        let m = checkpoint::parse_manifest(&raw, &catalog.manifest_sha256, maximum)?;
        let configured = self
            .config
            .config
            .chains
            .iter()
            .find(|c| c.key == chain)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        if m.reference.block.chain_key != chain
            || m.reference.owner_service != configured.owner_service
            || m.reference.owner_assignment_version != configured.assignment_version
            || self.config.config.journal.kafka.topics.get(chain) != Some(&m.cursor.topic)
        {
            return Err(err("CHECKPOINT_CATALOG_AUTHORITY"));
        }
        let directory = format!("{}/public-v2/{}", store.base_url, m.sha256);
        let manifest_url = format!("{directory}/manifest.json");
        if catalog.manifest_url != manifest_url {
            return Err(err("CHECKPOINT_CATALOG_LOCATION"));
        }
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()
            .map_err(|_| err("CHECKPOINT_DOWNLOAD_CLIENT"))?;
        let token = self
            .config
            .config
            .journal
            .source_auth_tokens
            .get(&store.base_url)
            .map(String::as_str);
        let manifest = download(&client, &manifest_url, token, 65536).await?;
        let downloaded = checkpoint::parse_manifest(&manifest, &catalog.manifest_sha256, maximum)?;
        if downloaded.sha256 != m.sha256 || manifest != raw {
            return Err(err("CHECKPOINT_CATALOG_CONTENT"));
        }
        let payload = download(
            &client,
            &format!("{directory}/bootstrap.pb"),
            token,
            downloaded.size as usize,
        )
        .await?;
        let boot = checkpoint::decode(&manifest, &payload, &catalog.manifest_sha256, maximum)?;
        Ok(boot)
    }
    pub(crate) async fn remote_bootstrap(&self, source: &str, chain: &str) -> Result<Bootstrap> {
        let timeout = Duration::from_millis(self.config.config.journal.request_timeout_ms);
        tokio::time::timeout(timeout, async {
            let store = self
                .config
                .config
                .journal
                .checkpoint_store
                .as_ref()
                .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?;
            store.validate()?;
            let catalog = self.checkpoint_catalog(source, chain).await?;
            let boot = self.download_checkpoint(&catalog, chain, timeout).await?;
            // The catalogue attests exactly current state, not the newest-looking old file.
            let after = self.checkpoint_catalog(source, chain).await?;
            if serde_json::to_vec(&after).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))?
                != serde_json::to_vec(&catalog).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))?
            {
                return Err(err("CHECKPOINT_CATALOG_REVOKED"));
            }
            Ok(boot)
        })
        .await
        .map_err(|_| err("CHECKPOINT_DOWNLOAD_DEADLINE"))?
    }
    pub(crate) async fn owner_bootstrap(&self, source: &str, chain: &str) -> Result<Bootstrap> {
        if let Some(endpoint) = self.owner_state_control.get(source) {
            return self.state_control_checkpoint(endpoint, source, chain).await;
        }
        let raw = self
            .fetch_raw(
                source,
                &format!("{source}/internal/chains/{chain}/bootstrap"),
            )
            .await?;
        xone_kafka_transport::decode_bootstrap(&raw)
    }
}

#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod tests;

impl Api {
    async fn recovery_catalog(&self, source: &str, chain: &str) -> Result<RecoveryCatalog> {
        let raw = self
            .fetch_raw_limited(
                super::StateEndpoint::Owner(source),
                &format!("{source}/internal/chains/{chain}/checkpoint-recovery-catalog"),
                65536,
            )
            .await?;
        serde_json::from_slice(&raw).map_err(|_| err("CHECKPOINT_RECOVERY_CATALOG_INVALID"))
    }
    pub(super) async fn replay_remote_checkpoint(
        &self,
        source: &str,
        chain: &str,
    ) -> Result<(Bootstrap, Reader, Option<ArchiveRecoveryAttempt>)> {
        let started = unix_ns();
        let timeout = Duration::from_millis(self.config.config.journal.request_timeout_ms);
        let deadline = std::time::Instant::now() + timeout;
        tokio::time::timeout(timeout, async {
            let catalog = self.recovery_catalog(source, chain).await?;
            let cfg = self.config.clone();
            let target = recovery_target(
                &catalog,
                cfg.config.journal.max_payload_bytes,
                cfg.config.journal.kafka.max_tail_records,
            )?;
            let boot = self
                .download_checkpoint(&catalog.checkpoint, chain, timeout)
                .await?;
            // download_checkpoint verified both object digests and the full
            // manifest/Bootstrap identity before the native journal replay.
            let attempt = started.map(|started_unix_ns| ArchiveRecoveryAttempt {
                manifest_sha256: catalog.checkpoint.manifest_sha256.clone(),
                payload_sha256: catalog.checkpoint.manifest.sha256.clone(),
                checkpoint_reference: boot.snapshot.reference.clone(),
                checkpoint_cursor: boot.cursor.clone(),
                started_unix_ns,
            });
            let expected = catalog.head_reference.clone();
            let version = catalog.schema_version;
            if expected.block.timestamp_ms > xone_observability::now_ms().saturating_add(30000)
                || xone_observability::now_ms().saturating_sub(expected.block.timestamp_ms)
                    > cfg.config.startup.max_baseline_age_ms
            {
                return Err(err("BASELINE_TOO_OLD"));
            }
            let chain_key = chain.to_owned();
            let expected_topic_id = self.kafka_topic_id(chain)?;
            let (boot, reader) = tokio::task::spawn_blocking(move || {
                let remaining = || {
                    deadline
                        .checked_duration_since(std::time::Instant::now())
                        .filter(|d| !d.is_zero())
                        .ok_or_else(|| err("CHECKPOINT_REPLAY_DEADLINE"))
                };
                let k = &cfg.config.journal.kafka;
                let mut reader = super::open_kafka_reader(
                    &cfg,
                    &chain_key,
                    &boot.cursor,
                    &boot.snapshot.reference,
                    expected_topic_id.as_deref(),
                    remaining()?,
                )?;
                super::attest_kafka_snapshot(&cfg, &boot, &reader, deadline)?;
                // All intermediate views live only in this private replica.
                let staged = xone_state_replica::Replica::new(
                    cfg.config
                        .chains
                        .iter()
                        .map(|c| (c.key.clone(), c.owner_service.clone(), c.assignment_version))
                        .collect(),
                );
                staged.restore_owner_checkpoint(boot.snapshot.clone())?;
                let mut final_boot = boot;
                let mut frames = 0usize;
                while reader.cursor().offset < target.offset {
                    let before = reader.cursor();
                    let unit = reader.poll(remaining()?.min(Duration::from_millis(50)))?;
                    let position = reader.cursor();
                    if position != before {
                        frames = frames
                            .checked_add(1)
                            .ok_or_else(|| err("CHECKPOINT_REPLAY_FRAME_LIMIT"))?;
                    }
                    if frames > k.max_tail_records || position.offset > target.offset {
                        return Err(err("CHECKPOINT_REPLAY_CURSOR"));
                    }
                    if let Some(unit) = unit {
                        if !(unit.kind == "BLOCK_COMMIT"
                            || version == 2 && unit.kind == "ONLINE_BASELINE_COMMIT")
                            || !recovery_compatible(&unit.snapshot.reference, &expected, version)
                            || unit.snapshot.reference.journal_seq > expected.journal_seq
                        {
                            return Err(err("CHECKPOINT_REPLAY_REANCHOR"));
                        }
                        if unit.kind == "ONLINE_BASELINE_COMMIT" {
                            staged.install_baseline(unit.snapshot.clone())?;
                        } else {
                            staged.apply(xone_domain::Record {
                                reference: unit.snapshot.reference.clone(),
                                kind: unit.kind,
                                normalized_facts: unit.normalized_facts,
                                record_id: String::new(),
                                payload_hash: xone_domain::hash(&unit.snapshot.pools)?,
                                pools: unit.snapshot.pools.clone(),
                            })?;
                        }
                        final_boot = Bootstrap {
                            snapshot: unit.snapshot,
                            cursor: position,
                        };
                    }
                }
                if !reader.at_committed_boundary()
                    || reader.cursor() != target
                    || final_boot.cursor != target
                    || final_boot.snapshot.reference != expected
                {
                    return Err(err("CHECKPOINT_REPLAY_INCOMPLETE"));
                }
                staged.view(&chain_key)?;
                drop(staged);
                super::align_kafka_reader(
                    &cfg,
                    &chain_key,
                    final_boot,
                    reader,
                    deadline,
                    k.max_tail_records - frames,
                )
            })
            .await
            .map_err(|_| err("CHECKPOINT_REPLAY_TASK"))??;
            let after = self.recovery_catalog(source, chain).await?;
            if serde_json::to_vec(&after).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))?
                != serde_json::to_vec(&catalog).map_err(|_| err("CHECKPOINT_CATALOG_INVALID"))?
            {
                return Err(err("CHECKPOINT_CATALOG_REVOKED"));
            }
            let reader = tokio::task::spawn_blocking(move || {
                reader.verify_topic_id(super::kafka_recovery_remaining(deadline)?)?;
                Ok::<_, xone_domain::Error>(reader)
            })
            .await
            .map_err(|_| err("CHECKPOINT_REPLAY_TASK"))??;
            Ok((boot, reader, attempt))
        })
        .await
        .map_err(|_| err("CHECKPOINT_REPLAY_DEADLINE"))?
    }
}

#[cfg(test)]
#[path = "remote_checkpoint/live_rust_owner_tests.rs"]
mod live_rust_owner_tests;
