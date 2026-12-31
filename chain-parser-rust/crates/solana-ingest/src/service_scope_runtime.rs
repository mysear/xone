//! Owned async bridge. ScopeController runs on a blocking worker; its publish
//! request is serviced by the already-held chain actor. Kafka is never dropped.
use super::*;
use crate::{
    manifest_recovery::ManifestRecoverySource,
    owner_scope::*,
    scope::*,
    stream::{BankAccountState, CapturedFrame, CommittedBank},
};
use xone_control::Lease;
#[derive(Clone)]
pub(super) struct ScopeMaterial {
    pub chain: Chain,
    pub bank: Arc<CommittedBank>,
    pub intermediate_parents: Vec<crate::stream::BankAnchor>,
    pub parent_account_state: Option<BankAccountState>,
    pub receipt: CapturedFrame,
    pub timestamp_ms: u64,
    pub source: String,
    pub session_payload_bytes: Option<u64>,
}
// The source is built and verified on the exact immutable subset used by the
// decoder. Only this module can construct the pair used for publication.
pub(super) struct VerifiedScope {
    material: ScopeMaterial,
    source: ManifestRecoverySource,
}
impl VerifiedScope {
    pub(super) fn material(&self) -> &ScopeMaterial {
        &self.material
    }
}
struct PublishRequest {
    cancel: Cancellation,
    job: ScopeJob,
    publication: Publication,
    reply: tokio::sync::oneshot::Sender<ScopeResult<()>>,
}
impl Parser {
    pub(super) fn scope_target(
        &self,
        boot: &Chain,
        admitted: &Chain,
        discovered: &BTreeMap<String, u64>,
    ) -> Result<Chain> {
        let db = self.stores[&boot.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let previous = db.persisted_snapshot()?;
        let mut ids = previous
            .as_ref()
            .map(|s| {
                s.pools
                    .iter()
                    .map(|p| p.pool_id.clone())
                    .collect::<std::collections::BTreeSet<_>>()
            })
            .unwrap_or_else(|| boot.pools.iter().map(|p| p.id.clone()).collect());
        ids.extend(db.scope_demands()?);
        ids.extend(discovered.keys().cloned());
        let mut target = admitted.clone();
        target.pools.retain(|p| ids.contains(&p.id));
        if target.pools.is_empty() {
            if let Some(first) = admitted.pools.first() {
                target.pools.push(first.clone());
            }
        }
        Ok(target)
    }
    pub(super) fn bank_subset(material: &ScopeMaterial, chain: &Chain) -> Result<CommittedBank> {
        let keys = crate::rpc::required_scope(chain)?
            .iter()
            .map(|id| crate::bank_manifest::key(id))
            .collect::<Result<std::collections::BTreeSet<_>>>()?;
        let bank = &material.bank;
        let accounts = bank
            .accounts
            .iter()
            .filter(|(id, _)| keys.contains(*id))
            .map(|(id, a)| (*id, a.clone()))
            .collect::<BTreeMap<_, _>>();
        if accounts.len() != keys.len() {
            return Err(err("SCOPE_DEPENDENCIES_INCOMPLETE"));
        }
        Ok(CommittedBank {
            bank: bank.bank.clone(),
            blockhash: bank.blockhash.clone(),
            block_height: bank.block_height,
            block_time: bank.block_time,
            parent: bank.parent.clone(),
            accounts,
            account_versions: bank
                .account_versions
                .iter()
                .filter(|((id, _), _)| keys.contains(id))
                .map(|(k, v)| (*k, v.clone()))
                .collect(),
            transactions: bank.transactions.clone(),
        })
    }
    pub(super) fn verified_scope(
        &self,
        chain: &Chain,
        material: ScopeMaterial,
    ) -> Result<(Snapshot, VerifiedScope)> {
        let cfg = self.config.config.yellowstone.get(&chain.key)
            .ok_or_else(|| err("SCOPE_STREAM_CONFIG"))?;
        let subset = Self::bank_subset(&material, chain)?;
        let (snapshot, source) = crate::manifest_recovery::restore_with_source(
            chain, &subset, material.timestamp_ms, &material.receipt, cfg,
        )?;
        Ok((snapshot, VerifiedScope { material, source }))
    }
    pub(super) fn prepare_cached_scope(
        &self,
        original: &Chain,
        ids: &[String],
        deadline: Option<tokio::time::Instant>,
    ) -> Result<(Chain, Snapshot, VerifiedScope)> {
        super::check_scope_budget(deadline)?;
        let material = self
            .certified
            .lock()
            .map_err(|_| err("SCOPE_CACHE_LOCK"))?
            .get(&original.key)
            .cloned()
            .ok_or_else(|| err("POOL_SCOPE_STREAM_RECOVERY_PENDING"))?;
        let status = self.stream_status(&original.key)?;
        if status.phase != "LIVE"
            || !status.session_committed
            || status.pending_scope_session.is_some()
            || status.session_id != material.receipt.frame.source.session_id
            || status.wal_generation != material.receipt.wal_generation
            || status.committed_cursor != material.receipt.cursor.sequence
        {
            return Err(err("POOL_SCOPE_STREAM_RECOVERY_PENDING"));
        }
        let (admitted, identity, discovered) = self.admitted_chain(original)?;
        let evidence: StreamEvidence =
            serde_json::from_str(&material.source).map_err(|_| err("SCOPE_CACHE_PROVENANCE"))?;
        if identity.as_deref() != Some(&evidence.catalog_identity) {
            return Err(err("POOL_SCOPE_STREAM_RECOVERY_PENDING"));
        }
        let mut target = self.scope_target(original, &admitted, &BTreeMap::new())?;
        for id in ids {
            if discovered.get(id).is_some_and(|slot| material.bank.bank.slot <= *slot) {
                return Err(err("POOL_SCOPE_STREAM_RECOVERY_PENDING"));
            }
            if !target.pools.iter().any(|p| p.id == *id) {
                target.pools.push(
                    admitted
                        .pools
                        .iter()
                        .find(|p| p.id == *id)
                        .cloned()
                        .ok_or_else(|| err("POOL_NOT_IN_ADMITTED_CATALOG"))?,
                );
            }
        }
        let (mut snapshot, verified) = self.verified_scope(&target, material)?;
        let material = verified.material();
        let published = self.stores[&original.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?
            .persisted_snapshot()?
            .ok_or_else(|| err("POOL_SCOPE_STREAM_RECOVERY_PENDING"))?;
        if published.reference.block != snapshot.reference.block || published.source != material.source {
            return Err(err("POOL_SCOPE_STREAM_RECOVERY_PENDING"));
        }
        snapshot.source = material.source.clone();
        snapshot.history_gaps = published.history_gaps;
        snapshot.history_gap_archive = published.history_gap_archive;
        Ok((target, snapshot, verified))
    }

    // Called under the original actor and only before a publication starts.
    // Durable demands are allowed, an unresolved publication or stream handoff
    // precludes certifying that the old scope remains usable.
    pub(super) async fn retained_scope_ready(&self, key: &str, expected: &SnapshotRef) -> bool {
        if !self.stores[key]
            .lock()
            .is_ok_and(|db| db.settled_scope(expected).is_ok())
        {
            return false;
        }
        self.checked_current(key)
            .await
            .is_ok_and(|snapshot| snapshot.reference == *expected)
            && self.stream_status(key).is_ok_and(|status| {
                status.phase == "LIVE"
                    && status.session_committed
                    && status.pending_scope_session.is_none()
            })
    }
    pub(super) async fn checked_current(&self, key: &str) -> Result<Snapshot> {
        self.checked_current_for_read(key, None).await
    }

    // Record the actual failing barrier. CHAIN_NOT_READY can also mean a
    // stopped stream or an invisible store, neither of which permits retry.
    pub(super) async fn checked_current_for_read(
        &self,
        key: &str,
        mut publishing: Option<&mut Option<StreamStatus>>,
    ) -> Result<Snapshot> {
        if self.source.is_some() {
            return self.current(key);
        }
        let versioned = self.config.config.yellowstone.contains_key(key);
        let chain = self
            .config
            .config
            .chains
            .iter()
            .find(|c| c.key == key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let lease = self.writers[key]
            .lock()
            .await
            .as_ref()
            .map(|w| w.lease.clone());
        self.check_owner_authority(chain, lease.as_ref()).await?;
        let snapshot = self.current_for_read(key, publishing.as_deref_mut())?;
        if let (Some(pg), Some(lease)) = (self.control.get(), lease.as_ref()) {
            tokio::time::timeout(
                Duration::from_millis(self.config.config.control.renewal_ms),
                pg.check_committed_reference(lease, &snapshot.reference),
            )
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
        }
        {
            let db = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if versioned {
                db.check_scope_snapshot(&snapshot.reference)?;
            } else if db
                .persisted_snapshot()?
                .is_none_or(|actual| actual.reference != snapshot.reference)
            {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
        }
        self.check_owner_authority(chain, lease.as_ref()).await?;
        if let (Some(pg), Some(lease)) = (self.control.get(), lease.as_ref()) {
            tokio::time::timeout(
                Duration::from_millis(self.config.config.control.renewal_ms),
                pg.check_committed_reference(lease, &snapshot.reference),
            )
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
        }
        let current = self.current_for_read(key, publishing.as_deref_mut())?;
        if current.reference != snapshot.reference {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        {
            let db = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if versioned {
                db.check_scope_snapshot(&snapshot.reference)?;
            } else if db
                .persisted_snapshot()?
                .is_none_or(|actual| actual.reference != snapshot.reference)
            {
                return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
            }
        }
        // Last authority I/O is after the last owner state I/O. The original
        // bank timestamp is checked once more after this operation as well.
        if let (Some(pg), Some(lease)) = (self.control.get(), lease.as_ref()) {
            tokio::time::timeout(
                Duration::from_millis(self.config.config.control.renewal_ms),
                pg.check_committed_reference(lease, &snapshot.reference),
            )
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
        } else if versioned {
            let expected = Fence {
                chain_key: chain.key.clone(),
                chain_identity: chain.genesis_hash.clone(),
                owner: chain.owner_service.clone(),
                assignment: chain.assignment_version,
                generation: snapshot.reference.online_generation,
                canonical_epoch: snapshot.reference.canonical_epoch,
                writer_epoch: snapshot.reference.writer_epoch,
                adapter_version: snapshot.reference.adapter_set_hash.clone(),
                schema_version: snapshot.reference.schema_version.to_string(),
            };
            self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .check_embedded_scope(Some(&expected))?;
        }
        // No await follows this local read barrier. A finalized incomplete bank
        // or a new receipt session may have revoked visibility during PG I/O.
        let current = self.current_for_read(key, publishing.as_deref_mut())?;
        if current.reference != snapshot.reference {
            return Err(err("SCOPE_READY_REFERENCE_CHANGED"));
        }
        if versioned {
            let evidence: StreamEvidence = serde_json::from_str(&snapshot.source)
                .map_err(|_| err("SCOPE_CACHE_PROVENANCE"))?;
            let status = self
                .stream_statuses
                .get(key)
                .ok_or_else(|| err("STREAM_NOT_CONFIGURED"))?
                .lock()
                .map_err(|_| err("STREAM_STATUS_LOCK"))?;
            let db = self.stores[key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if status.phase != "LIVE" {
                if let Some(marker) = publishing.filter(|_| status.publishing_bank()) {
                    *marker = Some(status.clone());
                }
                return Err(err("CHAIN_NOT_READY"));
            }
            if status.session_id != evidence.session_id
                || status.wal_generation != evidence.wal_generation
                || status.catalog_identity != evidence.catalog_identity
                || db
                    .current()
                    .is_none_or(|s| s.reference != snapshot.reference)
            {
                return Err(err("CHAIN_NOT_READY"));
            }
        }
        let now = now_ms();
        if snapshot.reference.block.timestamp_ms > now.saturating_add(30000)
            || now.saturating_sub(snapshot.reference.block.timestamp_ms)
                > self.config.config.baseline_age_ms(&chain.key)
        {
            return Err(err("BASELINE_TOO_OLD"));
        }
        Ok(snapshot)
    }
    pub(super) async fn publish_scope_unit(
        &self,
        chain: &Chain,
        snapshot: Snapshot,
        verified: VerifiedScope,
        decision: Decision,
        mut writer: Option<&mut Writer>,
    ) -> Result<()> {
        let VerifiedScope { material, mut source } = verified;
        if material.chain.key != chain.key || material.chain.genesis_hash != chain.genesis_hash {
            return Err(err("SCOPE_SOURCE_CHAIN_CHANGED"));
        }
        let cfg = self
            .config
            .config
            .yellowstone
            .get(&chain.key)
            .ok_or_else(|| err("SCOPE_STREAM_CONFIG"))?;
        let now = now_ms();
        let ttl = self.config.config.control.lease_ttl_ms;
        let fence = Fence {
            chain_key: chain.key.clone(),
            chain_identity: chain.genesis_hash.clone(),
            owner: chain.owner_service.clone(),
            assignment: chain.assignment_version,
            generation: snapshot.reference.online_generation,
            canonical_epoch: snapshot.reference.canonical_epoch,
            writer_epoch: snapshot.reference.writer_epoch,
            adapter_version: snapshot.reference.adapter_set_hash.clone(),
            schema_version: snapshot.reference.schema_version.to_string(),
        };
        let lease = writer.as_ref().map(|w| w.lease.clone());
        let authority = self.scope_authority(lease.clone(), fence.clone());
        let until = match writer.as_ref() {
            Some(active) => scope_lease_until(
                now,
                ttl,
                active.lease.expires_ms,
                active
                    .deadline(&self.config)
                    .saturating_duration_since(std::time::Instant::now()),
            )?,
            None => now.saturating_add(ttl),
        };
        let limits = FileScopeLimits {
            max_jobs: cfg.max_catalog_pools.min(cfg.max_wal_records) as u64,
            max_account_bytes: cfg.max_stream_bytes as u64,
            max_retained_jobs: cfg.max_catalog_pools.min(cfg.max_wal_records) as u64,
            max_snapshot_bytes: cfg.max_stream_bytes as u64,
            attempt_lease_ms: self
                .config
                .config
                .journal
                .kafka
                .transaction_timeout_ms
                .saturating_add(2 * self.config.config.control.renewal_ms)
                .saturating_add(self.config.config.journal.request_timeout_ms),
            max_authority_lease_ms: ttl,
        };
        let (send, mut receive) = tokio::sync::mpsc::channel::<PublishRequest>(1);
        let bridge: PublishBridge = Arc::new(move |cancel, job, publication| {
            let (reply, wait) = tokio::sync::oneshot::channel();
            send.blocking_send(PublishRequest {
                cancel: cancel.clone(),
                job: job.clone(),
                publication,
                reply,
            })
            .map_err(|_| ScopeError::StoreClosed)?;
            wait.blocking_recv().map_err(|_| ScopeError::StoreClosed)?
        });
        let db = self
            .stores
            .get(&chain.key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?
            .clone();
        let backend = OwnerScopeStore::new(db, limits, Arc::new(now_ms), authority, Some(bridge))
            .map_err(scope_error)?;
        if lease.is_none() && matches!(decision, Decision::Baseline { .. }) {
            self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?
                .issue_embedded_scope(&fence, until)?;
        }
        #[cfg(test)]
        self.await_publish_test_gate("issue_embedded_scope").await;
        let begin = backend.clone();
        let begin_fence = fence.clone();
        tokio::task::spawn_blocking(move || begin.begin(begin_fence, until))
            .await
            .map_err(|_| err("SCOPE_WORKER_JOIN"))?
            .map_err(scope_error)?;
        #[cfg(test)]
        self.await_publish_test_gate("begin").await;
        source.estimates = self.scope_timing.restore_estimates(
            &snapshot.reference, &material.receipt.frame.source.source_id,
        );
        let mut baseline = scope_timing::Baseline::Current;
        if let Some(base) = self
            .certified
            .lock()
            .map_err(|_| err("SCOPE_CACHE_LOCK"))?
            .get(&chain.key)
            .cloned()
        {
            if let Ok(bank) = Self::bank_subset(&base, chain) {
                if source.set_tail(
                    chain,
                    crate::manifest_recovery::TailBaseline {
                        bank: &bank,
                        receipt: &base.receipt,
                        timestamp_ms: base.timestamp_ms,
                    },
                    cfg.max_frame_bytes,
                ).is_ok() {
                    // set_tail proves a common session, generation and continuous
                    // parent. Its byte budget includes a worst-case allowance and
                    // final account image, neither of which is traffic consumed.
                    baseline = scope_timing::Baseline::Recent {
                        timestamp_ms: base.timestamp_ms,
                        bytes: material.session_payload_bytes.zip(base.session_payload_bytes)
                            .and_then(|(end, start)| end.checked_sub(start)),
                    };
                }
            }
        }
        let account_budgets = source.dependencies();
        let catalog = chain
            .pools
            .iter()
            .map(|pool| {
                let mut one = chain.clone();
                one.pools = vec![pool.clone()];
                Ok((
                    pool.id.clone(),
                    crate::rpc::required_scope(&one)?
                        .into_iter()
                        .map(|id| {
                            account_budgets
                                .get(&id)
                                .cloned()
                                .ok_or_else(|| err("SCOPE_DEPENDENCY_MISSING"))
                        })
                        .collect::<Result<Vec<_>>>()?,
                ))
            })
            .collect::<Result<BTreeMap<_, _>>>()?;
        let budget = ScopeLimits {
            max_jobs: cfg.max_catalog_pools.min(cfg.max_wal_records) as u64,
            max_account_bytes: cfg.max_stream_bytes as u64,
            max_tail_events: cfg.max_replay_records as u64,
            max_tail_bytes: cfg.max_stream_bytes as u64,
            max_tail_age_ms: self.config.config.baseline_age_ms(&chain.key),
            max_baseline_age_ms: self.config.config.baseline_age_ms(&chain.key),
            shard_accounts: 100,
        };
        let anchor = source.anchor();
        let controller = ScopeController::new(
            ScopeConfig {
                fence: fence.clone(),
                limits: budget.clone(),
                catalog,
                trusted_sources: vec![material.receipt.frame.source.source_id.clone()],
            },
            Arc::new(ProductionStore::new(Arc::new(backend.clone()))),
            now_ms,
        )
        .map_err(scope_error)?;
        let request = EnsurePoolScopeRequest {
            fence,
            anchor: anchor.clone(),
            pool_ids: chain.pools.iter().map(|p| p.id.clone()).collect(),
            budget,
            history_after: anchor.cursor,
        };
        let unit = Unit {
            kind: decision.kind().into(),
            snapshot: snapshot.clone(),
            normalized_facts: None,
        };
        if writer.is_none()
            && xone_kafka_transport::encode_unit(&unit)?.len()
                > self.config.config.journal.max_payload_bytes
        {
            return Err(err("SCOPE_UNIT_BUDGET"));
        }
        let task = tokio::task::spawn_blocking(move || {
            let cancel = Cancellation::new();
            let job = controller.ensure_pool_scope(&cancel, request)?;
            controller.recover(&cancel, &job.id, &mut source)?;
            Ok::<_, ScopeError>(source.selected)
        });
        tokio::pin!(task);
        loop {
            tokio::select! {
             Some(request)=receive.recv()=>{
              let result=async {
               self.check_owner_authority(chain,lease.as_ref()).await?;
               self.validate_stream_publication(chain,&unit.snapshot)?;
               let prepare=backend.clone();let cancel=request.cancel.clone();let job=request.job.clone();let prepared_unit=unit.clone();
               tokio::task::spawn_blocking(move||prepare.prepare(&cancel,&job,request.publication,&prepared_unit)).await.map_err(|_|err("SCOPE_WORKER_JOIN"))?.map_err(scope_error)?;
               #[cfg(test)]
               self.await_publish_test_gate("prepare").await;
               let cursor = if let Some(active) = writer.as_deref_mut() {
                   let pg = self.control.get().ok_or_else(|| err("CONTROL_REQUIRED"))?;
                   let parser = self.clone();
                   let chain = Arc::new(chain.clone());
                   let cancel = request.cancel.clone();
                   let (ready_parser, ready_chain, ready_cancel) = (parser.clone(), chain.clone(), cancel.clone());
                   let gate = move |snapshot: &Snapshot| {
                       parser.check_startup_open()?;
                       cancel.check().map_err(scope_error)?;
                       parser.validate_stream_publication(&chain, snapshot)
                   };
                   let ready = move |snapshot: &Snapshot| {
                       ready_parser.check_startup_open()?;
                       ready_cancel.check().map_err(scope_error)?;
                       if ready_parser.source.is_some() || !ready_parser.config.config.yellowstone.contains_key(&ready_chain.key) {
                           return Ok(());
                       }
                       normal_stream::require_fresh(&ready_parser, &ready_chain, snapshot.reference.block.timestamp_ms)
                   };
                   match &decision {
                       Decision::Block { predecessor } => active.publish_block_guarded(
                           pg, &self.config, unit.clone(), predecessor.clone(), gate, ready,
                       ).await?,
                       Decision::Baseline { .. } => active.publish_guarded(
                           pg, &self.config, unit.clone(), gate, ready,
                       ).await?,
                   }
               } else {
                   xone_kafka_transport::Cursor {
                       topic: format!("local-owner/{}", chain.key),
                       partition: 0,
                       offset: i64::try_from(unit.snapshot.reference.journal_seq).map_err(|_| err("SEQUENCE_OVERFLOW"))?,
                   }
               };
               self.check_owner_authority(chain,lease.as_ref()).await?;
               self.validate_stream_publication(chain,&unit.snapshot)?;
               self.stores[&chain.key].lock().map_err(|_|err("STATE_LOCK_POISONED"))?.apply_prepared(cursor)?;
               #[cfg(test)]
               self.await_publish_test_gate("apply").await;
               // Final I/O is followed by both real authority and original bank freshness.
               self.check_owner_authority(chain,lease.as_ref()).await?;
               self.validate_applied_stream_publication(chain,&unit.snapshot)?;
               Ok::<_,xone_domain::Error>(())
              }.await;
              if result.is_err(){if let Ok(mut store)=self.stores[&chain.key].lock(){store.mark_uncertain();}}
              let _=request.reply.send(result.map_err(|e|ScopeError::Storage(e.0)));
             }
             result=&mut task=>{
              let result=match result {Ok(result)=>result.map_err(scope_error),Err(_)=>Err(err("SCOPE_WORKER_JOIN"))};
              if let Ok(Some((kind, elapsed))) = result {
               let reference = &unit.snapshot.reference;
               self.scope_timing.record_restore(reference, kind, elapsed);
               let chosen = if kind == BaselineKind::RecentSnapshot { baseline } else { scope_timing::Baseline::Current };
               self.scope_timing.applied_bank(reference, chosen);
              } else if let Err(error)=result {
               // The actor remains held while reopening and reconciling the exact intent.
               if let Some(active)=writer.as_deref_mut(){self.reconcile_scope_writer(chain,active).await?;}
               else {self.reconcile_local_scope(chain)?;}
               return Err(error);
              }
              return Ok(());
             }
            }
        }
    }
    fn scope_authority(&self, lease: Option<Lease>, fence: Fence) -> CheckAuthority {
        let pg = self.control.get().cloned();
        let handle = tokio::runtime::Handle::current();
        let timeout = self.config.config.control.renewal_ms;
        let store = self.stores[&fence.chain_key].clone();
        let owner_session = store.lock().map(|s| s.scope_session).unwrap_or(0);
        Arc::new(move |requested| {
            store
                .lock()
                .map_err(|_| ScopeError::StoreClosed)?
                .check_open_session(owner_session)
                .map_err(|_| ScopeError::FenceChanged)?;
            if *requested != fence {
                return Err(ScopeError::FenceChanged);
            }
            if let (Some(pg), Some(lease)) = (&pg, &lease) {
                let result = handle.block_on(async {
                    tokio::time::timeout(
                        Duration::from_millis(timeout),
                        pg.check_scope_authority(
                            lease,
                            xone_control::OwnerFence {
                                chain_key: &requested.chain_key,
                                owner_service: &requested.owner,
                                assignment: requested.assignment,
                                generation: requested.generation,
                                canonical_epoch: requested.canonical_epoch,
                                journal_seq: None,
                            },
                            0,
                        ),
                    )
                    .await
                    .map_err(|_| ScopeError::FenceChanged)?
                    .map_err(|_| ScopeError::FenceChanged)
                });
                result?;
                store
                    .lock()
                    .map_err(|_| ScopeError::StoreClosed)?
                    .check_open_session(owner_session)
                    .map_err(|_| ScopeError::FenceChanged)
            } else {
                let db = store.lock().map_err(|_| ScopeError::StoreClosed)?;
                db.check_embedded_scope(Some(requested))
                    .map_err(|_| ScopeError::FenceChanged)
            }
        })
    }
    pub(super) async fn check_owner_authority(
        &self,
        chain: &Chain,
        lease: Option<&Lease>,
    ) -> Result<()> {
        if let Some(pg) = self.control.get() {
            let l = lease.ok_or_else(|| err("LEASE_NOT_OWNED"))?;
            if l.chain != chain.key
                || l.owner_service != chain.owner_service
                || l.assignment != chain.assignment_version
            {
                return Err(err("CONTROL_SCOPE_FENCE_MISMATCH"));
            }
            tokio::time::timeout(
                Duration::from_millis(self.config.config.control.renewal_ms),
                pg.check(l, 0),
            )
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
        } else {
            let db = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if self.config.config.yellowstone.contains_key(&chain.key) {
                db.check_embedded_scope(None)?;
            } else {
                db.check_open_session(db.scope_session)?;
            }
        }
        Ok(())
    }
    pub(super) fn reconcile_local_scope(&self, chain: &Chain) -> Result<()> {
        let mut db = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        if db.is_uncertain() {
            db.reopen()?;
        }
        crate::history_queue::reconcile_history(&mut db);
        if let Some(unit) = db.prepared()? {
            // Local owner has one atomic DB commit; an unapplied prepared record is
            // definitively uncommitted, unlike a broker transaction with unknown outcome.
            let actual = db.persisted_snapshot()?;
            if actual
                .as_ref()
                .is_some_and(|s| s.reference == unit.snapshot.reference)
            {
                return Err(err("LOCAL_PREPARED_COMMIT_CONFLICT"));
            }
            db.discard_prepared()?;
        }
        Ok(())
    }
    async fn reconcile_scope_writer(&self, chain: &Chain, active: &mut Writer) -> Result<()> {
        let pg = self.control.get().ok_or_else(|| err("CONTROL_REQUIRED"))?;
        active.close(pg, &self.config).await;
        let (previous, pending, archived_gap_floor) = {
            let mut db = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if db.is_uncertain() {
                db.reopen()?;
            }
            crate::history_queue::reconcile_history(&mut db);
            (
                db.previous(),
                db.prepared()?,
                crate::store::restored_floor(&db, &chain.key)?,
            )
        };
        let (opened, recovery) = Writer::open(
            pg,
            &self.config,
            chain,
            previous,
            pending,
            archived_gap_floor,
            self.standby_takeover(&chain.key),
        )
        .await?;
        *active = self
            .reconcile_opened_writer(pg, chain, opened, recovery)
            .await?;
        Ok(())
    }
}

fn scope_lease_until(now: u64, ttl_ms: u64, expires_ms: u64, remaining: Duration) -> Result<u64> {
    // Translate the writer's conservative monotonic window to the local wall
    // clock. The PostgreSQL wall-clock expiry can come from a different host.
    let remaining_ms = u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX);
    let until = expires_ms.min(now.saturating_add(ttl_ms.min(remaining_ms)));
    if until <= now {
        return Err(scope_error(ScopeError::FenceChanged));
    }
    Ok(until)
}

fn scope_error(error: ScopeError) -> xone_domain::Error {
    err(&error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_deadline_respects_writer_budget_and_database_expiry() {
        let now = 1_000;
        let ttl = 100;
        assert_eq!(
            scope_lease_until(now, ttl, 1_150, Duration::from_millis(90)).unwrap(),
            1_090
        );
        assert_eq!(
            scope_lease_until(now, ttl, 1_150, Duration::from_millis(110)).unwrap(),
            1_100
        );
        assert_eq!(
            scope_lease_until(now, ttl, 1_080, Duration::from_millis(90)).unwrap(),
            1_080
        );
        for (expires_ms, remaining) in [(1_150, Duration::ZERO), (1_000, Duration::from_millis(90))] {
            assert_eq!(
                scope_lease_until(now, ttl, expires_ms, remaining)
                    .unwrap_err()
                    .0,
                "SCOPE_FENCE_CHANGED"
            );
        }
    }
}
