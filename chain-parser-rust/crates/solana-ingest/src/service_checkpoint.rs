use super::{failure, Duration, HeaderMap, Json, Ordering, Parser, State, StatusCode, Value};
use crate::checkpoint_remote::{Remote, RemotePublication};
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, AtomicU64},
    Arc,
};
use xone_domain::{err, Result, SnapshotRef};
use xone_kafka_transport::checkpoint::local;
#[path = "service_checkpoint_reclaim.rs"]
mod reclaim;
fn same_era(a: &SnapshotRef, b: &SnapshotRef) -> bool {
    a.block.chain_key == b.block.chain_key
        && a.owner_service == b.owner_service
        && a.owner_assignment_version == b.owner_assignment_version
        && a.writer_epoch == b.writer_epoch
        && a.canonical_epoch == b.canonical_epoch
        && a.online_generation == b.online_generation
        && a.schema_version == b.schema_version
        && a.scope_hash == b.scope_hash
        && a.adapter_set_hash == b.adapter_set_hash
}
struct CancelOnDrop(Arc<AtomicBool>);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}
#[derive(Default)]
struct ObservedCheckpoint {
    observed: AtomicBool,
    source_ms: AtomicU64,
}
#[derive(Default)]
pub(super) struct Metrics {
    active: AtomicBool,
    pub(super) cycles: AtomicU64,
    pub(super) errors: AtomicU64,
    checkpoints: BTreeMap<String, ObservedCheckpoint>,
}
impl Metrics {
    pub(super) fn new(chains: impl Iterator<Item = String>) -> Self {
        Self {
            checkpoints: chains
                .map(|key| (key, ObservedCheckpoint::default()))
                .collect(),
            ..Self::default()
        }
    }

    fn record(&self, chain: &str, source_ms: u64) {
        let checkpoint = &self.checkpoints[chain];
        // Publication is serialized by checkpoint_gate. Keep timestamp zero distinct
        // from a process which has not completed its first publication.
        checkpoint.source_ms.store(source_ms, Ordering::Relaxed);
        checkpoint.observed.store(true, Ordering::Release);
    }

    pub(super) fn append_ages(&self, output: &mut String, now_ms: u64) {
        use std::fmt::Write;

        for (chain, checkpoint) in &self.checkpoints {
            let observed = checkpoint.observed.load(Ordering::Acquire);
            let _ = writeln!(
                output,
                "xone_checkpoint_observed{{chain={chain:?}}} {}",
                u8::from(observed)
            );
            if observed {
                let age = now_ms.saturating_sub(checkpoint.source_ms.load(Ordering::Relaxed));
                let _ = writeln!(
                    output,
                    "xone_checkpoint_age_seconds{{chain={chain:?}}} {}.{:03}",
                    age / 1000,
                    age % 1000
                );
            }
        }
    }
}
struct Active(Arc<Metrics>);
impl Drop for Active {
    fn drop(&mut self) {
        self.0.active.store(false, Ordering::Release);
    }
}
impl Parser {
    pub(super) async fn start_checkpoint_worker(&self) {
        let Some(c) = self
            .config
            .config
            .journal
            .checkpoint_store
            .as_ref()
            .filter(|c| c.publish_interval_ms > 0)
        else {
            return;
        };
        let mut task = self.checkpoint_task.lock().await;
        if task.is_some() || !self.started.load(Ordering::Acquire) || *self.stream_stop.borrow() {
            return;
        }
        let interval = Duration::from_millis(c.publish_interval_ms);
        let parser = self.clone();
        *task = Some(tokio::spawn(async move {
            parser
                .checkpoint_metrics
                .active
                .store(true, Ordering::Release);
            let _active = Active(parser.checkpoint_metrics.clone());
            let mut stop = parser.stream_stop.subscribe();
            let mut next = 0usize;
            loop {
                if *stop.borrow() || parser.config.config.chains.is_empty() {
                    return;
                }
                let chain = &parser.config.config.chains[next % parser.config.config.chains.len()];
                next = (next + 1) % parser.config.config.chains.len();
                let result = parser.publish_checkpoints(Some(&chain.key)).await;
                if *stop.borrow() {
                    return;
                }
                parser
                    .checkpoint_metrics
                    .cycles
                    .fetch_add(1, Ordering::Relaxed);
                match result {
                    Err(error) => {
                        parser
                            .checkpoint_metrics
                            .errors
                            .fetch_add(1, Ordering::Relaxed);
                        parser.logger.event(
                            "warn",
                            "checkpoint.failed",
                            serde_json::json!({"chain_key":chain.key,"error_code":error.0}),
                        );
                    }
                    Ok(value) => {
                        let count = value["remote_checkpoints"].as_array().map_or(0, Vec::len);
                        if count > 0 {
                            parser.logger.event("info","checkpoint.uploaded",serde_json::json!({"chain_key":chain.key,"checkpoint_count":count,"periodic":true}));
                        }
                    }
                }
                tokio::select! {_=stop.changed()=>return,_=tokio::time::sleep(interval)=>{}}
            }
        }));
    }
    async fn publish_checkpoints(&self, only: Option<&str>) -> Result<Value> {
        let mut stop = self.stream_stop.subscribe();
        tokio::select! {
            result=tokio::time::timeout(Duration::from_millis(self.config.config.journal.request_timeout_ms),self.write_checkpoints(only))=>result.map_err(|_|err("CHECKPOINT_DEADLINE"))?,
            _=stop.changed()=>Err(err("CHECKPOINT_CANCELLED")),
        }
    }
    async fn checkpoint_guard(&self, key: &str, reference: &SnapshotRef) -> Result<()> {
        if *self.stream_stop.borrow() {
            return Err(err("CHECKPOINT_OWNER_CLOSED"));
        }
        let after = self.checked_current(key).await?;
        if *self.stream_stop.borrow() || !same_era(reference, &after.reference) {
            return Err(err("CHECKPOINT_SOURCE_REVOKED"));
        }
        Ok(())
    }
    async fn recovery_checkpoint_catalog(
        &self,
        key: &str,
    ) -> Result<xone_kafka_transport::checkpoint::RecoveryCatalog> {
        use xone_kafka_transport::checkpoint::{self, RecoveryCatalog};
        if !self.started.load(Ordering::Acquire) || *self.stream_stop.borrow() {
            return Err(err("CHECKPOINT_OWNER_CLOSED"));
        }
        let before = self.checked_current(key).await?;
        let (head, cursor) = self
            .stores
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap_head()?;
        if head != before.reference {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        let store = self
            .config
            .config
            .journal
            .checkpoint_store
            .as_ref()
            .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?
            .clone();
        let directory = self
            .config
            .resolve(&self.config.config.state.path)
            .join("checkpoints")
            .join(key.replace(':', "-"));
        let maximum = self.config.config.journal.max_payload_bytes;
        let max_tail = self.config.config.journal.kafka.max_tail_records;
        let timeout = Duration::from_millis(self.config.config.journal.request_timeout_ms);
        let expected_cursor = cursor.clone();
        let expected_head = head.clone();
        let catalog = tokio::task::spawn_blocking(move || {
            let remote = Remote::new(&store, "", timeout)?;
            let raw = local::candidate(&directory, &remote.candidate_name())?;
            let p: RemotePublication =
                serde_json::from_slice(&raw).map_err(|_| err("CHECKPOINT_CANDIDATE_INVALID"))?;
            let canonical =
                serde_json::to_vec(&p).map_err(|_| err("CHECKPOINT_CANDIDATE_INVALID"))?;
            if raw != canonical || p.manifest_url != remote.manifest_url(&p.manifest) {
                return Err(err("CHECKPOINT_CANDIDATE_LOCATION"));
            }
            let catalog = RecoveryCatalog {
                schema_version: 2,
                checkpoint: p,
                head_reference: head,
                head_cursor: checkpoint::ManifestCursor {
                    topic: cursor.topic,
                    partition: cursor.partition,
                    next_offset: cursor.offset.to_string(),
                },
            };
            checkpoint::recovery_target(&catalog, maximum, max_tail)?;
            let path = directory
                .join("public-v2")
                .join(&catalog.checkpoint.manifest.sha256)
                .join("manifest.json");
            let (_, manifest, _) =
                local::objects(&path, &catalog.checkpoint.manifest_sha256, maximum)?;
            if manifest
                != serde_json::to_vec(&catalog.checkpoint.manifest)
                    .map_err(|_| err("CHECKPOINT_MANIFEST_INVALID"))?
                || local::certificate(&path, &remote.marker_name())? != canonical
            {
                return Err(err("CHECKPOINT_CANDIDATE_CONTENT"));
            }
            Ok::<_, xone_domain::Error>(catalog)
        })
        .await
        .map_err(|_| err("CHECKPOINT_FILE_TASK"))??;
        let after = self.checked_current(key).await?;
        let actual = self.stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap_head()?;
        if *self.stream_stop.borrow()
            || after.reference != expected_head
            || actual != (expected_head, expected_cursor)
        {
            return Err(err("CHECKPOINT_CATALOG_SOURCE_CHANGED"));
        }
        Ok(catalog)
    }
    async fn current_checkpoint_catalog(&self, key: &str) -> Result<RemotePublication> {
        if !self.started.load(Ordering::Acquire) || *self.stream_stop.borrow() {
            return Err(err("CHECKPOINT_OWNER_CLOSED"));
        }
        let before = self.checked_current(key).await?;
        let c = self
            .config
            .config
            .journal
            .checkpoint_store
            .as_ref()
            .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?;
        let boot = {
            let store = self
                .stores
                .get(key)
                .ok_or_else(|| err("UNKNOWN_CHAIN"))?
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let boot = store.bootstrap()?;
            if boot.snapshot.reference != before.reference {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
            boot
        };
        let copy = self.clone();
        let maximum = self.config.config.journal.max_payload_bytes;
        let key = key.to_owned();
        let reference = before.reference.clone();
        let c = c.clone();
        let result = tokio::task::spawn_blocking(move || {
            let directory = copy
                .config
                .resolve(&copy.config.config.state.path)
                .join("checkpoints")
                .join(key.replace(':', "-"));
            let plan = local::prepare(&directory, &boot, maximum)?;
            let pin = plan.pin();
            let manifest = plan.manifest().clone();
            drop(plan);
            let path = directory
                .join("public-v2")
                .join(&manifest.sha256)
                .join("manifest.json");
            let loaded = local::read(&path, &pin, maximum)?;
            if loaded.snapshot.reference != reference || loaded.cursor != boot.cursor {
                return Err(err("CHECKPOINT_CATALOG_IDENTITY"));
            }
            let remote = Remote::new(
                &c,
                "",
                Duration::from_millis(copy.config.config.journal.request_timeout_ms),
            )?;
            let expected = RemotePublication {
                manifest_url: remote.manifest_url(&manifest),
                manifest_sha256: pin,
                manifest,
            };
            let encoded = serde_json::to_vec(&expected)
                .map_err(|_| err("CHECKPOINT_CERTIFICATE_ENCODING"))?;
            if local::certificate(&path, &remote.marker_name())? != encoded {
                return Err(err("CHECKPOINT_CATALOG_UNPUBLISHED"));
            }
            Ok::<_, xone_domain::Error>(expected)
        })
        .await
        .map_err(|_| err("CHECKPOINT_FILE_TASK"))??;
        let after = self
            .checked_current(&before.reference.block.chain_key)
            .await?;
        if *self.stream_stop.borrow() || after.reference != before.reference {
            return Err(err("CHECKPOINT_CATALOG_SOURCE_CHANGED"));
        }
        let cursor = self.stores[&before.reference.block.chain_key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap()?
            .cursor;
        if cursor.topic != result.manifest.cursor.topic
            || cursor.partition != result.manifest.cursor.partition
            || cursor.offset.to_string() != result.manifest.cursor.next_offset
        {
            return Err(err("CHECKPOINT_CATALOG_SOURCE_CHANGED"));
        }
        Ok(result)
    }

    async fn write_checkpoints(&self, only: Option<&str>) -> Result<Value> {
        let mut gate = self.checkpoint_gate.clone().lock_owned().await;
        if !self.started.load(Ordering::Acquire) || *self.stream_stop.borrow() {
            return Err(err("CHECKPOINT_OWNER_CLOSED"));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel_on_drop = CancelOnDrop(cancelled.clone());
        let mut publications = Vec::new();
        let mut remote_publications = Vec::new();
        for chain in self
            .config
            .config
            .chains
            .iter()
            .filter(|c| only.is_none_or(|key| c.key == key))
        {
            let before = self.checked_current(&chain.key).await?;
            let boot = {
                let store = self.stores[&chain.key]
                    .lock()
                    .map_err(|_| err("STATE_LOCK_POISONED"))?;
                let boot = match store.bootstrap() {
                    Ok(boot) => boot,
                    Err(error)
                        if self.config.config.journal.transport == "http-development"
                            && error.0 == "BOOTSTRAP_NOT_READY" =>
                    {
                        continue
                    }
                    Err(error) => return Err(error),
                };
                if boot.snapshot.reference != before.reference {
                    return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
                }
                boot
            };
            let directory = self
                .config
                .resolve(&self.config.config.state.path)
                .join("checkpoints")
                .join(chain.key.replace(':', "-"));
            let reference = boot.snapshot.reference.clone();
            let copy = self.clone();
            let key = chain.key.clone();
            let stopped = cancelled.clone();
            let maximum = self.config.config.journal.max_payload_bytes;
            let budget = self
                .config
                .config
                .journal
                .checkpoint_store
                .as_ref()
                .and_then(|store| store.local_budget.clone());
            let base = self
                .config
                .config
                .journal
                .checkpoint_store
                .as_ref()
                .map(|store| store.base_url.clone())
                .unwrap_or_default();
            let root = directory.clone();
            let (boot, mut plan) = tokio::task::spawn_blocking(move || {
                local::prepare(&root, &boot, maximum).map(|plan| (boot, plan))
            })
            .await
            .map_err(|_| err("CHECKPOINT_FILE_TASK"))??;
            let remote = if let Some(c) = &self.config.config.journal.checkpoint_store {
                let token = self
                    .config
                    .config
                    .journal
                    .source_auth_tokens
                    .get(&c.base_url)
                    .map(String::as_str)
                    .unwrap_or("");
                let remote = Remote::new(
                    c,
                    token,
                    Duration::from_millis(self.config.config.journal.request_timeout_ms),
                )?;
                if plan.needs_remote_lookup() {
                    let url = remote.manifest_url(plan.manifest());
                    if let Some(existing) = remote.get(&url, 65536).await? {
                        plan.match_existing(&existing)?;
                    }
                }
                Some(remote)
            } else {
                None
            };
            let (publication, returned_gate) = tokio::task::spawn_blocking(move || {
                let result = (|| {
                    if copy
                        .config
                        .config
                        .journal
                        .checkpoint_store
                        .as_ref()
                        .and_then(|store| store.local_retention.as_ref())
                        .is_some_and(|policy| policy.auto_reclaim)
                    {
                        reclaim::maintain(&copy, &key, &directory, &boot, &stopped)?;
                    }
                    if let Some(budget) = budget {
                        xone_kafka_transport::checkpoint::budget::admit_prepared(
                            &directory,
                            &plan,
                            &base,
                            &xone_kafka_transport::checkpoint::budget::Budget {
                                max_bytes: budget.max_bytes,
                                max_files: budget.max_files,
                                max_entries: budget.max_entries,
                            },
                            || {
                                if stopped.load(Ordering::Acquire) || *copy.stream_stop.borrow() {
                                    return Err(err("CHECKPOINT_CANCELLED"));
                                }
                                Ok(())
                            },
                        )?;
                    }
                    local::write_prepared(&directory, plan, || {
                        if stopped.load(Ordering::Acquire) || *copy.stream_stop.borrow() {
                            return Err(err("CHECKPOINT_CANCELLED"));
                        }
                        let current = copy.stores[&key]
                            .lock()
                            .map_err(|_| err("STATE_LOCK_POISONED"))?
                            .current()
                            .ok_or_else(|| err("CHECKPOINT_SOURCE_REVOKED"))?;
                        if !same_era(&reference, &current.reference) {
                            return Err(err("CHECKPOINT_SOURCE_REVOKED"));
                        }
                        Ok(())
                    })
                })();
                (result, gate)
            })
            .await
            .map_err(|_| err("CHECKPOINT_FILE_TASK"))?;
            gate = returned_gate;
            let publication = publication?;
            let after = self.checked_current(&chain.key).await?;
            if *self.stream_stop.borrow() || !same_era(&before.reference, &after.reference) {
                return Err(err("CHECKPOINT_SOURCE_REVOKED"));
            }
            if let Some(remote) = remote {
                self.checkpoint_guard(&chain.key, &before.reference).await?;
                let path = publication.manifest_path.clone();
                let pin = publication.manifest_sha256.clone();
                let (objects, returned_gate) = tokio::task::spawn_blocking(move || {
                    let objects = local::objects(&path, &pin, maximum);
                    (objects, gate)
                })
                .await
                .map_err(|_| err("CHECKPOINT_FILE_TASK"))?;
                gate = returned_gate;
                let (manifest, raw, payload) = objects?;
                remote
                    .payload(&raw, &payload, &publication.manifest_sha256, maximum)
                    .await?;
                self.checkpoint_guard(&chain.key, &before.reference).await?;
                let published = remote
                    .manifest(&manifest, &raw, &publication.manifest_sha256, maximum)
                    .await?;
                self.checkpoint_guard(&chain.key, &before.reference).await?;
                let certificate = serde_json::to_vec(&published)
                    .map_err(|_| err("CHECKPOINT_CERTIFICATE_ENCODING"))?;
                let tag = remote.marker_name();
                let candidate_tag = remote.candidate_name();
                let p = publication.clone();
                let key = chain.key.clone();
                let reference = before.reference.clone();
                let copy = self.clone();
                let stopped = cancelled.clone();
                let (saved, returned_gate) = tokio::task::spawn_blocking(move || {
                    let guard = || {
                        if stopped.load(Ordering::Acquire) || *copy.stream_stop.borrow() {
                            return Err(err("CHECKPOINT_CANCELLED"));
                        }
                        let current = copy.stores[&key]
                            .lock()
                            .map_err(|_| err("STATE_LOCK_POISONED"))?
                            .current()
                            .ok_or_else(|| err("CHECKPOINT_SOURCE_REVOKED"))?;
                        if !same_era(&reference, &current.reference) {
                            return Err(err("CHECKPOINT_SOURCE_REVOKED"));
                        }
                        Ok(())
                    };
                    let saved = local::certify(&p, maximum, &tag, &certificate, guard);
                    let saved = saved.and_then(|_| {
                        local::set_candidate(&p, &candidate_tag, &certificate, guard)
                    });
                    (saved, gate)
                })
                .await
                .map_err(|_| err("CHECKPOINT_FILE_TASK"))?;
                gate = returned_gate;
                saved?;
                self.checkpoint_guard(&chain.key, &before.reference).await?;
                if let Some(writer) = self.writers[&chain.key].lock().await.as_mut() {
                    writer.checkpoint_notice = Some(
                        xone_kafka_transport::checkpoint::notice::Notice::from_publication(&published)?,
                    );
                }
                remote_publications.push(published);
            }
            // The current head may have advanced in the same era during upload.
            // Only the source snapshot in the certified publication determines age.
            self.checkpoint_metrics
                .record(&chain.key, before.reference.block.timestamp_ms);
            publications.push(publication);
        }
        Ok(
            serde_json::json!({"manifests":[],"public_checkpoints":publications,"remote_checkpoints":remote_publications}),
        )
    }
}
pub(super) async fn publish(
    State(parser): State<Parser>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    parser.authorize(&headers).map_err(failure)?;
    parser
        .publish_checkpoints(None)
        .await
        .map(Json)
        .map_err(failure)
}
#[cfg(test)]
#[path = "service_checkpoint_tests.rs"]
mod tests;

pub(super) async fn catalog(
    State(parser): State<Parser>,
    headers: HeaderMap,
    super::Path(chain): super::Path<String>,
) -> std::result::Result<Json<RemotePublication>, (StatusCode, Json<Value>)> {
    parser.authorize(&headers).map_err(failure)?;
    tokio::time::timeout(
        Duration::from_millis(parser.config.config.journal.request_timeout_ms),
        parser.current_checkpoint_catalog(&chain),
    )
    .await
    .map_err(|_| failure(err("CHECKPOINT_DEADLINE")))?
    .map(Json)
    .map_err(failure)
}
#[cfg(test)]
#[path = "service_checkpoint_remote_tests.rs"]
mod remote_tests;

pub(super) async fn status(
    State(parser): State<Parser>,
    headers: HeaderMap,
) -> std::result::Result<Json<Value>, (StatusCode, Json<Value>)> {
    parser.authorize(&headers).map_err(failure)?;
    let interval = parser
        .config
        .config
        .journal
        .checkpoint_store
        .as_ref()
        .map_or(0, |c| c.publish_interval_ms);
    Ok(Json(
        serde_json::json!({"enabled":interval>0,"active":parser.checkpoint_metrics.active.load(Ordering::Acquire),"publish_interval_ms":interval,"completed_cycles":parser.checkpoint_metrics.cycles.load(Ordering::Relaxed),"failed_cycles":parser.checkpoint_metrics.errors.load(Ordering::Relaxed),"closed":*parser.stream_stop.borrow(),"local_budget":parser.config.config.journal.checkpoint_store.as_ref().and_then(|s|s.local_budget.as_ref())}),
    ))
}

#[cfg(test)]
#[path = "service_checkpoint_periodic_tests.rs"]
mod periodic_tests;

pub(super) async fn recovery_catalog(
    State(parser): State<Parser>,
    headers: HeaderMap,
    super::Path(chain): super::Path<String>,
) -> std::result::Result<
    Json<xone_kafka_transport::checkpoint::RecoveryCatalog>,
    (StatusCode, Json<Value>),
> {
    parser.authorize(&headers).map_err(failure)?;
    tokio::time::timeout(
        Duration::from_millis(parser.config.config.journal.request_timeout_ms),
        parser.recovery_checkpoint_catalog(&chain),
    )
    .await
    .map_err(|_| failure(err("CHECKPOINT_DEADLINE")))?
    .map(Json)
    .map_err(failure)
}
#[cfg(test)]
#[path = "service_checkpoint_recovery_tests.rs"]
mod recovery_tests;

impl Parser {
    async fn retention_plan(
        &self,
        key: &str,
    ) -> Result<xone_kafka_transport::checkpoint::retention::Plan> {
        let gate = self.checkpoint_gate.clone().lock_owned().await;
        if !self.started.load(Ordering::Acquire) || *self.stream_stop.borrow() {
            return Err(err("CHECKPOINT_OWNER_CLOSED"));
        }
        let config = self
            .config
            .config
            .journal
            .checkpoint_store
            .as_ref()
            .ok_or_else(|| err("CHECKPOINT_STORE_REQUIRED"))?;
        let policy = config
            .local_retention
            .as_ref()
            .ok_or_else(|| err("CHECKPOINT_RETENTION_UNAVAILABLE"))?;
        let policy = serde_json::from_value::<xone_kafka_transport::checkpoint::retention::Policy>(
            serde_json::to_value(policy).map_err(|_| err("CHECKPOINT_RETENTION_CONFIG"))?,
        )
        .map_err(|_| err("CHECKPOINT_RETENTION_CONFIG"))?;
        let before = self.checked_current(key).await?;
        let boot = self
            .stores
            .get(key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap()?;
        if boot.snapshot.reference != before.reference {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        let reference = boot.snapshot.reference.clone();
        let cursor = boot.cursor.clone();
        let copy = self.clone();
        let chain = key.to_owned();
        let base = config.base_url.clone();
        let maximum = self.config.config.journal.max_payload_bytes;
        let directory = self
            .config
            .resolve(&self.config.config.state.path)
            .join("checkpoints")
            .join(key.replace(':', "-"));
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(cancelled.clone());
        let observed = i64::try_from(xone_observability::now_ms())
            .map_err(|_| err("CHECKPOINT_RETENTION_CLOCK"))?;
        let result = tokio::task::spawn_blocking(move || {
            let _gate = gate;
            xone_kafka_transport::checkpoint::retention::plan(
                &directory,
                &boot,
                maximum,
                &base,
                &policy,
                observed,
                || {
                    if cancelled.load(Ordering::Acquire) || *copy.stream_stop.borrow() {
                        return Err(err("CHECKPOINT_CANCELLED"));
                    }
                    let actual = copy.stores[&chain]
                        .lock()
                        .map_err(|_| err("STATE_LOCK_POISONED"))?
                        .bootstrap_head()?;
                    if actual.0 != reference || actual.1 != cursor {
                        return Err(err("CHECKPOINT_RETENTION_SOURCE_CHANGED"));
                    }
                    Ok(())
                },
            )
        })
        .await
        .map_err(|_| err("CHECKPOINT_FILE_TASK"))??;
        let after = self.checked_current(key).await?;
        let actual = self.stores[key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .bootstrap_head()?;
        if *self.stream_stop.borrow()
            || after.reference != result.reference
            || actual.0 != result.reference
            || actual.1.offset.to_string() != result.cursor.next_offset
            || actual.1.topic != result.cursor.topic
            || actual.1.partition != result.cursor.partition
        {
            return Err(err("CHECKPOINT_RETENTION_SOURCE_CHANGED"));
        }
        Ok(result)
    }
}
pub(super) async fn retention_plan(
    State(parser): State<Parser>,
    headers: HeaderMap,
    super::Path(chain): super::Path<String>,
) -> std::result::Result<
    Json<xone_kafka_transport::checkpoint::retention::Plan>,
    (StatusCode, Json<Value>),
> {
    parser.authorize(&headers).map_err(failure)?;
    let mut stop = parser.stream_stop.subscribe();
    tokio::select! {
        result=tokio::time::timeout(Duration::from_millis(parser.config.config.journal.request_timeout_ms),parser.retention_plan(&chain))=>result.map_err(|_|failure(err("CHECKPOINT_RETENTION_DEADLINE")))?.map(Json).map_err(failure),
        _=stop.changed()=>Err(failure(err("CHECKPOINT_CANCELLED"))),
    }
}
#[cfg(test)]
#[path = "service_checkpoint_retention_tests.rs"]
mod retention_tests;
