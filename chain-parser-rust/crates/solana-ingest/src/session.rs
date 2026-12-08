use crate::service::standby::{read_warm_anchor, Takeover};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use xone_config::{Chain, ConfigSnapshot};
use xone_control::{Lease, Postgres};
use xone_domain::{err, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::{
    encode_unit, owner_replay_from_anchor, owner_replay_tail_with_connection, Cursor,
    KafkaProducer, Unit,
};
pub struct Writer {
    pub lease: Lease,
    producer: Option<KafkaProducer>,
    floor: SnapshotRef,
    takeover: bool,
    renewed: Instant,
}

fn warm_floor_is_current(
    lease: &Lease,
    previous: Option<&SnapshotRef>,
    floor: &SnapshotRef,
) -> bool {
    if floor.block.chain_key != lease.chain
        || floor.owner_service != lease.owner_service
        || floor.owner_assignment_version != lease.assignment
        || floor.writer_epoch >= lease.writer_epoch
        || floor.online_generation < lease.generation
        || floor.canonical_epoch < lease.canonical_epoch
        || floor.journal_seq < lease.journal_seq
    {
        return false;
    }
    previous
        .filter(|reference| reference.journal_seq != 0)
        .is_none_or(|previous| {
            floor.writer_epoch >= previous.writer_epoch
                && floor.online_generation >= previous.online_generation
                && floor.canonical_epoch >= previous.canonical_epoch
                && (floor.journal_seq > previous.journal_seq || floor == previous)
        })
}
impl Writer {
    pub(crate) async fn open(
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        chain: &Chain,
        previous: Option<SnapshotRef>,
        pending: Option<Unit>,
        standby: Option<Takeover<'_>>,
    ) -> Result<(Self, Option<Cursor>)> {
        let budget = Duration::from_millis(cfg.config.control.renewal_ms);
        let projection = tokio::time::timeout(
            budget,
            pg.project(
                &chain.key,
                &chain.owner_service,
                chain.assignment_version,
                &cfg.public_hash,
                &cfg.release,
            ),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))
        .and_then(|result| result);
        if projection.is_err() {
            if let Some(standby) = &standby {
                standby.authority_change.send_replace(());
            }
        }
        projection?;
        let acquire_started = Instant::now();
        let lease = tokio::time::timeout(
            budget,
            pg.acquire(
                &chain.key,
                &chain.owner_service,
                chain.assignment_version,
                &cfg.config.control.instance_id,
                cfg.config.control.lease_ttl_ms,
            ),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))
        .and_then(|result| result);
        if let (Ok(_), Some(standby)) = (&lease, &standby) {
            // This instance now holds the lease. Invalidate observations that
            // the read-only mirror started before the acquire completed.
            standby.authority_change.send_replace(());
        }
        let lease = lease?;
        // The acquired lease is not yet installed in Parser.writers. Every
        // initialization/validation Result error must release it here, or a
        // tolerant peer can mistake this process's leaked lease for standby.
        let cleanup_lease = lease.clone();
        let initialization = async {
            let config = cfg.clone();
            let ch = chain.clone();
            let prepared_sequence = pending.as_ref().map(|p| p.snapshot.reference.journal_seq);
            let mirror_store = standby.as_ref().filter(|_| pending.is_none()).map(|standby| Arc::clone(standby.store));
            let replay_lease = lease.clone();
            let replay_previous = previous.clone();
            let opened = tokio::task::spawn_blocking(move || {
                let k = &config.config.journal.kafka;
                let connection = k.connection(&config.root)?;
                let timeout = Duration::from_millis(k.transaction_timeout_ms);
                let topic = k
                    .topics
                    .get(&ch.key)
                    .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
                let producer = KafkaProducer::open_with_connection(
                    &connection,
                    topic,
                    &format!("xone.canonical.{}", ch.key),
                    k.chunk_bytes,
                    config.config.journal.max_payload_bytes,
                    timeout,
                )?;
                let max_bytes = config.config.journal.max_payload_bytes;
                let warm = mirror_store.and_then(|store| {
                    // The optimisation gets one shared deadline. The fallback
                    // retains its original independent full-tail budget.
                    let deadline = Instant::now() + (timeout / 4).min(Duration::from_secs(2));
                    let anchor = read_warm_anchor(&store, &ch, topic, max_bytes, config.config.startup.max_baseline_age_ms).ok().flatten()?;
                    if anchor.unit.snapshot.reference.writer_epoch >= replay_lease.writer_epoch {
                        return None;
                    }
                    let latest = owner_replay_from_anchor(&connection, topic, &anchor, max_bytes, k.max_tail_records, deadline).ok()?;
                    if !warm_floor_is_current(&replay_lease, replay_previous.as_ref(), &latest.unit.snapshot.reference) {
                        return None;
                    }
                    let begin = anchor.position.as_ref()?.begin_offset;
                    Some((latest, (anchor.cursor.offset, begin)))
                });
                if let Some((latest, offsets)) = warm {
                    return Ok((producer, Some(latest), None, Some(offsets)));
                }
                let (latest, matched) = owner_replay_tail_with_connection(
                    &connection,
                    topic,
                    max_bytes,
                    k.max_tail_records,
                    timeout,
                    prepared_sequence,
                )?;
                Ok::<_, xone_domain::Error>((producer, latest, matched, None))
            })
            .await
            .map_err(|_| err("KAFKA_INIT_TASK"))?;
            let (producer, latest, matched, warm) = opened?;
            let latest_progress = latest.as_ref().map(|row| (row.unit.snapshot.reference.journal_seq, row.cursor.offset));
            let latest = latest.map(|row| row.unit);
            let (floor, pending) = tokio::time::timeout(budget, async {
                if warm.is_some() {
                    pg.check(&lease, 0).await?;
                }
                if let Some(reference) = previous.as_ref().filter(|r| r.journal_seq != 0) {
                    pg.check_journal_assignment(&lease, reference).await?;
                }
                let floor = if let Some(u) = &latest {
                    let reference = &u.snapshot.reference;
                    pg.check_journal_assignment(&lease, reference).await?;
                    reference.clone()
                } else {
                    previous.ok_or_else(|| err("EMPTY_JOURNAL_INITIAL_REFERENCE_REQUIRED"))?
                };
                // A prepare from a previous assignment can never be applied
                // or republished by the new assignment, even if it committed.
                let pending = if let Some(intent) = pending {
                    pg.check_journal_assignment(&lease, &intent.snapshot.reference)
                        .await?
                        .then_some(intent)
                } else {
                    None
                };
                Ok::<_, xone_domain::Error>((floor, pending))
            })
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
            let mut recovery = None;
            let mut retry = None;
            if let Some(p) = pending {
                p.snapshot
                    .validate(&chain.owner_service, chain.assignment_version)?;
                if p.snapshot.reference.block.chain_key != chain.key {
                    return Err(err("JOURNAL_CHAIN_MISMATCH"));
                }
                if let Some(proof) = &matched {
                    let actual = &proof.unit.snapshot;
                    actual.validate(&chain.owner_service, chain.assignment_version)?;
                    if actual.reference.block.chain_key != chain.key {
                        return Err(err("JOURNAL_CHAIN_MISMATCH"));
                    }
                    // A newer writer can consume a sequence left uncommitted.
                    if actual.reference.writer_epoch <= p.snapshot.reference.writer_epoch {
                        if actual.reference != p.snapshot.reference
                            || encode_unit(&proof.unit)? != encode_unit(&p)?
                        {
                            return Err(err("PREPARED_JOURNAL_CONFLICT"));
                        }
                        recovery = Some(proof.cursor.clone());
                    }
                }
                if recovery.is_none() && p.kind == "ONLINE_SCOPE_REVOKED" {
                    if let Some(actual) = latest {
                        let mut predecessor = p.snapshot.clone();
                        predecessor.reference.journal_seq = predecessor
                            .reference
                            .journal_seq
                            .checked_sub(1)
                            .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
                        if predecessor == actual.snapshot && actual.kind == "ONLINE_BASELINE_COMMIT"
                        {
                            // Recover the exact immutable intent under the newly acquired lease
                            // and Kafka transactional fence. Its original reference must match
                            // the committed predecessor; it is not a new old-writer proposal.
                            retry = Some(p);
                        } else if actual.snapshot.reference.journal_seq
                            <= p.snapshot.reference.journal_seq
                            || actual.snapshot.reference.online_generation
                                <= p.snapshot.reference.online_generation
                        {
                            return Err(err("REVOCATION_FLOOR_CONFLICT"));
                        }
                    } else {
                        return Err(err("REVOCATION_BASELINE_MISSING"));
                    }
                }
            }
            let mut writer = Self {
                lease,
                producer: Some(producer),
                floor,
                takeover: true,
                renewed: acquire_started,
            };
            if let Some(intent) = retry {
                recovery = Some(writer.publish(pg, cfg, intent).await?);
            }
            if let (Some(standby), Some((journal_seq, offset))) = (standby, latest_progress) {
                if let Some((anchor_offset, scan_start)) = warm {
                    standby.logger.event("info", "standby_takeover_anchor_verified", json!({
                        "chain_key": chain.key, "anchor_offset": anchor_offset, "journal_seq": journal_seq,
                        "offset": offset, "scan_start": scan_start,
                    }));
                } else {
                    standby.logger.event("info", "standby_takeover_full_tail", json!({
                        "chain_key": chain.key, "journal_seq": journal_seq, "offset": offset,
                    }));
                }
            }
            Ok((writer, recovery))
        }
        .await;
        if initialization.is_err() {
            // Use a fresh bounded cleanup allowance even if initialization's
            // request/transaction deadline has already expired.
            let _ = tokio::time::timeout(budget, pg.release(&cleanup_lease)).await;
        }
        initialization
    }

    pub async fn baseline(
        &mut self,
        pg: &Postgres,
        cfg: &ConfigSnapshot,
        snapshot: &mut Snapshot,
    ) -> Result<()> {
        let mut floor = self.floor.clone();
        if !self.takeover {
            floor.writer_epoch = 0;
        }
        if snapshot.reference.canonical_epoch > floor.canonical_epoch {
            floor.canonical_epoch = snapshot.reference.canonical_epoch;
        }
        let lease = tokio::time::timeout(
            Duration::from_millis(cfg.config.control.renewal_ms),
            pg.allocate_baseline(&self.lease, &floor),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))??;
        snapshot.reference.writer_epoch = lease.writer_epoch;
        snapshot.reference.online_generation = lease.generation;
        snapshot.reference.canonical_epoch = lease.canonical_epoch;
        snapshot.reference.journal_seq = lease.journal_seq + 1;
        self.lease = lease;
        self.takeover = false;
        Ok(())
    }

    pub(super) fn committed_floor(&self) -> Option<&SnapshotRef> {
        (self.floor.journal_seq != 0).then_some(&self.floor)
    }

    pub fn revocation(&self, old: &Snapshot) -> Result<Unit> {
        if old.reference != self.floor || old.reference.writer_epoch != self.lease.writer_epoch {
            return Err(err("REVOCATION_FLOOR_MISMATCH"));
        }
        let mut revoked = old.clone();
        revoked.reference.journal_seq = revoked
            .reference
            .journal_seq
            .checked_add(1)
            .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
        Ok(Unit {
            kind: "ONLINE_SCOPE_REVOKED".into(),
            snapshot: revoked,
            normalized_facts: None,
        })
    }
    pub async fn heartbeat(&mut self, pg: &Postgres, cfg: &ConfigSnapshot) -> Result<()> {
        if self.renewed.elapsed() < Duration::from_millis(cfg.config.control.renewal_ms) {
            return Ok(());
        }
        let renew_started = Instant::now();
        self.lease = tokio::time::timeout(
            Duration::from_millis(cfg.config.control.renewal_ms),
            pg.renew(&self.lease, cfg.config.control.lease_ttl_ms),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))??;
        self.renewed = renew_started;
        Ok(())
    }
    pub async fn publish(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
    ) -> Result<Cursor> {
        self.publish_guarded(pg, cfg, unit, |_| Ok(())).await
    }

    pub(super) async fn publish_guarded(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
        gate: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
    ) -> Result<Cursor> {
        let reference = &unit.snapshot.reference;
        if reference.writer_epoch != self.lease.writer_epoch {
            let mut revocation = self.floor.clone();
            revocation.journal_seq = revocation.journal_seq.checked_add(1)
                .ok_or_else(|| err("SEQUENCE_OVERFLOW"))?;
            // Takeover can replay the exact prepared revocation of the
            // committed predecessor under its original journal reference.
            if !self.takeover || unit.kind != "ONLINE_SCOPE_REVOKED" || *reference != revocation {
                return Err(err("CONTROL_COMMIT_FENCE_MISMATCH"));
            }
        }
        let mut producer = self
            .producer
            .take()
            .ok_or_else(|| err("KAFKA_SESSION_SEALED"))?;
        let handle = tokio::runtime::Handle::current();
        let control = pg.clone();
        let lease = self.lease.clone();
        let config = cfg.clone();
        let work_unit = unit.clone();
        let (producer, result) = tokio::task::spawn_blocking(move || {
            let result = producer.publish(&work_unit, || {
                handle.block_on(async {
                    tokio::time::timeout(
                        Duration::from_millis(config.config.control.renewal_ms),
                        control.check_owner_fence(
                            &lease,
                            &work_unit.snapshot.reference,
                            config.config.control.min_commit_remaining_ms,
                        ),
                    )
                    .await
                    .map_err(|_| err("CONTROL_DEADLINE"))?
                })?;
                gate(&work_unit.snapshot)
            });
            (producer, result)
        })
        .await
        .map_err(|_| err("KAFKA_PUBLISH_TASK"))?;
        self.producer = Some(producer);
        let cursor = result?;
        tokio::time::timeout(
            Duration::from_millis(cfg.config.control.renewal_ms),
            pg.committed(&self.lease, &unit.snapshot.reference),
        )
        .await
        .map_err(|_| err("CONTROL_DEADLINE"))??;
        self.floor = unit.snapshot.reference;
        Ok(cursor)
    }
    pub fn deadline(&self, cfg: &ConfigSnapshot) -> Instant {
        self.renewed + Duration::from_millis(cfg.config.control.lease_ttl_ms)
    }
    pub async fn close(&mut self, pg: &Postgres, cfg: &ConfigSnapshot) {
        self.producer.take();
        let _ = tokio::time::timeout(
            Duration::from_millis(cfg.config.control.renewal_ms),
            pg.release(&self.lease),
        )
        .await;
    }
}

#[test]
fn warm_floor_requires_current_assignment_and_all_authoritative_watermarks() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let previous = snapshot.reference;
    let lease = Lease {
        chain: previous.block.chain_key.clone(),
        owner_service: previous.owner_service.clone(),
        assignment: previous.owner_assignment_version,
        holder: "new-holder".to_owned(),
        writer_epoch: previous.writer_epoch + 1,
        expires_ms: 0,
        generation: previous.online_generation,
        canonical_epoch: previous.canonical_epoch,
        journal_seq: previous.journal_seq,
    };
    assert!(warm_floor_is_current(&lease, Some(&previous), &previous));
    let mut changed = previous.clone();
    changed.block.hash = "different-block".to_owned();
    assert!(!warm_floor_is_current(&lease, Some(&previous), &changed));
    let mut changed = previous.clone();
    changed.owner_assignment_version += 1;
    assert!(!warm_floor_is_current(&lease, None, &changed));
    let mut changed = previous.clone();
    changed.online_generation -= 1;
    assert!(!warm_floor_is_current(&lease, None, &changed));
    let mut changed = previous.clone();
    changed.canonical_epoch -= 1;
    assert!(!warm_floor_is_current(&lease, None, &changed));
    let mut changed = previous.clone();
    changed.writer_epoch = lease.writer_epoch;
    assert!(!warm_floor_is_current(&lease, None, &changed));
    let mut changed = previous;
    changed.journal_seq -= 1;
    assert!(!warm_floor_is_current(&lease, None, &changed));
}
