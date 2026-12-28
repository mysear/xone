//! Read a current owner-qualified catalogue, download only configured immutable
//! objects, and re-attest the same catalogue before handing state to recovery.
use super::{Api, Duration};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};
use xone_domain::{err, Result, SnapshotRef};
use xone_kafka_transport::{
    checkpoint::{
        self, recovery_compatible, recovery_target, RecoveryCatalog, RemotePublication as Catalog,
    },
    Bootstrap, Cursor, Reader, Unit,
};

pub(super) struct ArchiveRecoveryAttempt {
    manifest_sha256: String,
    payload_sha256: String,
    checkpoint_reference: SnapshotRef,
    checkpoint_cursor: Cursor,
    started_unix_ns: u64,
    object_reads: Option<ArchiveObjectReads>,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    object_reads: Option<ArchiveObjectReads>,
}

#[derive(Clone, serde::Serialize)]
struct ArchiveObjectReads {
    manifest: ObjectReadObservation,
    #[serde(flatten)]
    parts: BTreeMap<String, ObjectReadObservation>,
}

impl ArchiveObjectReads {
    // Parts come from the pinned manifest, including legacy single-object
    // checkpoints above the shard threshold. Missing metadata drops the
    // entire provider claim without invalidating a verified bootstrap.
    fn complete(
        manifest: Option<ObjectReadObservation>,
        parts: &[checkpoint::PayloadPart<'_>],
        observations: Vec<Option<ObjectReadObservation>>,
    ) -> Option<Self> {
        let manifest = manifest?;
        if parts.is_empty() || observations.len() != parts.len() {
            return None;
        }
        let mut reads = BTreeMap::new();
        for (index, (part, observation)) in parts.iter().zip(observations).enumerate() {
            let read = observation?;
            if read.size != part.size {
                return None;
            }
            let role = if parts.len() == 1 {
                "payload".to_owned()
            } else {
                format!("shard_{index:04}")
            };
            reads.insert(role, read);
        }
        Some(Self {
            manifest,
            parts: reads,
        })
    }

    fn within_recovery(&self, started: u64, finished: u64) -> bool {
        let mut requests = BTreeSet::new();
        let mut urls = BTreeSet::new();
        let mut previous = started;
        // Zero-padded shard keys sort in the order the downloader read them.
        for read in std::iter::once(&self.manifest).chain(self.parts.values()) {
            let [start, end] = read.read_unix_ns;
            if start < previous
                || start >= end
                || end > finished
                || !requests.insert(&read.request_id)
                || !urls.insert(&read.url_sha256)
            {
                return false;
            }
            previous = end;
        }
        true
    }
}

#[derive(Clone, serde::Serialize)]
struct ObjectReadObservation {
    url_sha256: String,
    request_id: String,
    host_id_sha256: String,
    version_id: String,
    storage_class: Option<String>,
    size: usize,
    read_unix_ns: [u64; 2],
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
            object_reads: self
                .object_reads
                .filter(|reads| reads.within_recovery(self.started_unix_ns, finished_unix_ns)),
        })
    }
}

impl ArchiveRecoveryReceipt {
    pub(super) fn version(&self) -> u32 {
        match &self.object_reads {
            None => 1,
            Some(reads) if reads.parts.len() == 1 => 2,
            Some(_) => 3,
        }
    }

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

fn single_header<'a>(
    headers: &'a reqwest::header::HeaderMap,
    name: &'static str,
) -> Option<&'a str> {
    let all = headers.get_all(name);
    let mut values = all.iter();
    let value = values.next()?.to_str().ok()?;
    values.next().is_none().then_some(value)
}

fn object_read(
    url: &reqwest::Url,
    headers: &reqwest::header::HeaderMap,
    size: usize,
    started: u64,
    finished: u64,
) -> Option<ObjectReadObservation> {
    if url.scheme() != "https" || started >= finished {
        return None;
    }
    let request_id = single_header(headers, "x-amz-request-id")?;
    let host_id = single_header(headers, "x-amz-id-2")?;
    let version_id = single_header(headers, "x-amz-version-id")?;
    let storage_class = if headers.contains_key("x-amz-storage-class") {
        let value = single_header(headers, "x-amz-storage-class")?;
        if !(1..=64).contains(&value.len())
            || !value
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        {
            return None;
        }
        Some(value.into())
    } else {
        None
    };
    if !(8..=128).contains(&request_id.len())
        || !request_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        || !(8..=512).contains(&host_id.len())
        || !host_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"+/=_-".contains(&b))
        || version_id.is_empty()
        || version_id.len() > 1024
        || version_id == "null"
        || !version_id
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b',')
    {
        return None;
    }
    Some(ObjectReadObservation {
        url_sha256: hex::encode(Sha256::digest(url.as_str().as_bytes())),
        request_id: request_id.into(),
        host_id_sha256: hex::encode(Sha256::digest(host_id.as_bytes())),
        version_id: version_id.into(),
        storage_class,
        size,
        read_unix_ns: [started, finished],
    })
}

async fn download(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    limit: usize,
) -> Result<(Vec<u8>, Option<ObjectReadObservation>)> {
    let request = client.get(url);
    let request = if let Some(token) = token.filter(|t| !t.is_empty()) {
        request.bearer_auth(token)
    } else {
        request
    };
    let started = unix_ns();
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
    let read = started.and_then(|start| {
        object_read(
            response.url(),
            response.headers(),
            result.len(),
            start,
            unix_ns()?,
        )
    });
    Ok((result, read))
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
    ) -> Result<(Bootstrap, Option<ArchiveObjectReads>)> {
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
        let (manifest, manifest_read) = download(&client, &manifest_url, token, 65536).await?;
        let downloaded = checkpoint::parse_manifest(&manifest, &catalog.manifest_sha256, maximum)?;
        if downloaded.sha256 != m.sha256 || manifest != raw {
            return Err(err("CHECKPOINT_CATALOG_CONTENT"));
        }
        let mut payload = Vec::with_capacity(downloaded.size as usize);
        let parts = downloaded.parts()?;
        let mut observations = Vec::with_capacity(parts.len());
        for part in &parts {
            let (raw, observation) = download(
                &client,
                &format!("{directory}/{}", part.name),
                token,
                part.size,
            )
            .await?;
            if raw.len() != part.size || hex::encode(Sha256::digest(&raw)) != part.sha256 {
                return Err(err("CHECKPOINT_PAYLOAD_CHECKSUM"));
            }
            payload.extend_from_slice(&raw);
            observations.push(observation);
        }
        let boot = checkpoint::decode(&manifest, &payload, &catalog.manifest_sha256, maximum)?;
        let reads = ArchiveObjectReads::complete(manifest_read, &parts, observations);
        Ok((boot, reads))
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
            let (boot, _) = self.download_checkpoint(&catalog, chain, timeout).await?;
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
mod solana_replay_tests;
#[cfg(test)]
mod tests;

fn replay_unit(
    staged: &xone_state_replica::Replica,
    unit: Unit,
    position: Cursor,
    target: &Cursor,
    expected: &SnapshotRef,
    version: u32,
) -> Result<Option<Bootstrap>> {
    if !(unit.kind == "BLOCK_COMMIT" || version == 2 && unit.kind == "ONLINE_BASELINE_COMMIT")
        || !recovery_compatible(&unit.snapshot.reference, expected, version)
        || unit.snapshot.reference.journal_seq > expected.journal_seq
    {
        return Err(err("CHECKPOINT_REPLAY_REANCHOR"));
    }
    // Only the target needs a second copy for activation. Intermediate
    // snapshots can move straight into the private replica.
    let head = (position == *target).then(|| Bootstrap {
        snapshot: unit.snapshot.clone(),
        cursor: position,
    });
    if unit.kind == "ONLINE_BASELINE_COMMIT" {
        staged.install_baseline(unit.snapshot)?;
    } else if expected.block.chain_key.starts_with("solana:") {
        staged.apply_journal_snapshot(unit.kind, unit.snapshot, unit.normalized_facts)?;
    } else {
        staged.apply_journal(
            unit.kind,
            unit.snapshot.reference,
            unit.snapshot.pools,
            unit.normalized_facts,
        )?;
    }
    Ok(head)
}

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
            let (boot, object_reads) = self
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
                object_reads,
            });
            let expected = catalog.head_reference.clone();
            let version = catalog.schema_version;
            if !self.baseline_is_fresh(
                chain,
                expected.block.timestamp_ms,
                xone_observability::now_ms(),
            ) {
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
                let staged = xone_state_replica::Replica::with_quote_policy(
                    cfg.config
                        .chains
                        .iter()
                        .map(|c| (c.key.clone(), c.owner_service.clone(), c.assignment_version))
                        .collect(),
                    xone_state_replica::QuoteViewBudget::default(),
                    super::quote_policy(&cfg)?,
                );
                let mut final_boot = (boot.cursor == target).then(|| boot.clone());
                staged.restore_owner_checkpoint(boot.snapshot)?;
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
                        final_boot =
                            replay_unit(&staged, unit, position, &target, &expected, version)?;
                    }
                }
                let final_boot = final_boot.ok_or_else(|| err("CHECKPOINT_REPLAY_INCOMPLETE"))?;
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
