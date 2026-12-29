use crate::block_commit::{self, Head, BASELINE, BLOCK};
use crate::service::standby::{read_warm_anchor, Takeover};
use serde_json::json;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use xone_config::{Chain, ConfigSnapshot};
use xone_control::{BaselineStamp, JournalRecoveryFloor, Lease, Postgres};
use xone_domain::{err, Gap, HistoryGapArchiveRef, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::{
    check_baseline_capacity, check_block_capacity, encode_unit, owner_replay_from_anchor_with_topic_id,
    owner_replay_tail_with_topic_id, Cursor, KafkaProducer, OwnerTailReplay, Unit,
};
pub struct Writer {
    pub(crate) checkpoint_notice: Option<xone_kafka_transport::checkpoint::notice::Notice>,
    pub lease: Lease,
    producer: Option<KafkaProducer>,
    topic_id: String,
    floor: Option<SnapshotRef>,
    floor_evidence: Option<(String, Vec<Gap>, Option<HistoryGapArchiveRef>)>,
    opened_gap_archive: Option<(SnapshotRef, Cursor, HistoryGapArchiveRef)>,
    takeover: bool,
    renewed: Instant,
}

#[derive(Clone)]
enum Publication {
    Baseline,
    Block(SnapshotRef),
    Revocation(SnapshotRef),
}

async fn publish_with_producer<P, F, Fut>(
    slot: &mut Option<P>,
    producer: P,
    publication: &Publication,
    delivery: Result<Cursor>,
    operation: F,
) -> Result<Cursor>
where
    F: FnOnce(Result<Cursor>) -> Fut,
    Fut: std::future::Future<Output = Result<Cursor>>,
{
    let mut held = Some(producer);
    if !matches!(publication, Publication::Block(_)) {
        *slot = held.take();
    }
    let result = operation(delivery).await;
    if matches!(publication, Publication::Block(_)) && result.is_ok() {
        *slot = held.take();
    }
    result
}

// Keep both database checks inside the same callback deadline. The check
// with a server-clock lease margin must be the last I/O before EndTxn.
async fn check_block_fences<F: std::future::Future<Output = Result<()>>>(
    predecessor: impl std::future::Future<Output = Result<()>>,
    cfg: &ConfigSnapshot,
    owner: impl FnOnce(u64) -> F,
) -> Result<()> {
    predecessor.await?;
    owner(cfg.config.control.min_commit_remaining_ms).await
}

// Broker errors may include dynamic details. Only expose fixed labels.
fn warm_fallback(error: xone_domain::Error) -> Result<(&'static str, &'static str)> {
    Ok(match error.0.as_str() {
        "KAFKA_TOPIC_ID_CHANGED" => return Err(error),
        "STANDBY_PENDING" => ("eligibility", "PENDING_UNIT"),
        "STANDBY_ANCHOR_READ" => ("anchor_read", "READ_OR_VALIDATION_FAILED"),
        "STANDBY_ANCHOR_UNAVAILABLE" => ("anchor_read", "NO_ELIGIBLE_ANCHOR"),
        "STANDBY_ANCHOR_EPOCH" => ("anchor_read", "WRITER_EPOCH"),
        "STANDBY_STALE_FLOOR" => ("floor_check", "STALE_OR_CONFLICTING_FLOOR"),
        "KAFKA_TAIL_DEADLINE" => ("anchor_replay", "TAIL_DEADLINE"),
        "KAFKA_TOPIC_ID_DEADLINE" => ("anchor_replay", "TOPIC_ID_DEADLINE"),
        "KAFKA_WARM_ANCHOR_CONFLICT" => ("anchor_replay", "ANCHOR_CONFLICT"),
        "KAFKA_WARM_ANCHOR_RANGE" => ("anchor_replay", "ANCHOR_RANGE"),
        _ => ("anchor_replay", "REPLAY_FAILED"),
    })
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
    {
        return false;
    }
    check_retained_journal_floor(lease.journal_seq, previous, floor).is_ok()
}

fn check_retained_journal_floor(
    pg_sequence: u64,
    local: Option<&SnapshotRef>,
    tail: &SnapshotRef,
) -> Result<()> {
    let local = local.filter(|reference| reference.journal_seq != 0);
    if tail.journal_seq < pg_sequence
        || local.is_some_and(|previous| {
            tail.journal_seq < previous.journal_seq
                || tail.writer_epoch < previous.writer_epoch
                || tail.online_generation < previous.online_generation
                || tail.canonical_epoch < previous.canonical_epoch
                || (tail.journal_seq == previous.journal_seq && tail != previous)
        })
    {
        return Err(err("JOURNAL_COMMITTED_FLOOR_CONFLICT"));
    }
    Ok(())
}

fn check_restored_gap_floor(
    archived: &(SnapshotRef, Cursor),
    retained: Option<(&SnapshotRef, &Cursor)>,
    expired: Option<&(JournalRecoveryFloor, Cursor)>,
) -> Result<()> {
    let (reference, cursor) = archived;
    let (tail, position) = retained
        .or_else(|| expired.map(|(proof, position)| (&proof.reference, position)))
        .ok_or_else(|| err("HISTORY_GAP_ARCHIVE_JOURNAL_CONFLICT"))?;
    if check_retained_journal_floor(0, Some(reference), tail).is_err()
        || position.topic != cursor.topic
        || position.partition != cursor.partition
        || if tail.journal_seq == reference.journal_seq {
            position.offset != cursor.offset
        } else {
            position.offset <= cursor.offset
        }
    {
        return Err(err("HISTORY_GAP_ARCHIVE_JOURNAL_CONFLICT"));
    }
    Ok(())
}

fn recovery_journal_floor<'a>(
    pg_sequence: u64,
    local: Option<&'a SnapshotRef>,
    tail: Option<&'a SnapshotRef>,
    fully_clipped: bool,
    has_pending: bool,
) -> Result<Option<&'a SnapshotRef>> {
    if let Some(tail) = tail {
        check_retained_journal_floor(pg_sequence, local, tail)?;
        return Ok(Some(tail));
    }
    if fully_clipped && has_pending {
        return Err(err("JOURNAL_PENDING_COMMIT_UNPROVEN"));
    }
    // An expired log needs a durable local commit at the exact PG watermark.
    // A full scan that proves no commits from the origin is only a fresh start.
    let local_sequence = local.map_or(0, |reference| reference.journal_seq);
    if local_sequence != pg_sequence || fully_clipped != (pg_sequence != 0) {
        return Err(err("JOURNAL_COMMITTED_FLOOR_MISSING"));
    }
    Ok(local.filter(|reference| reference.journal_seq != 0))
}

fn may_bind_journal_topic(
    pg_sequence: u64,
    local: Option<&SnapshotRef>,
    tail: Option<&SnapshotRef>,
    fully_clipped: bool,
    has_pending: bool,
) -> bool {
    let durable = local.filter(|reference| reference.journal_seq != 0);
    match tail {
        Some(tail) => durable == Some(tail),
        None => !fully_clipped && pg_sequence == 0 && durable.is_none() && !has_pending,
    }
}

fn revocation_predecessor(unit: &Unit) -> Result<Snapshot> {
    if unit.kind != "ONLINE_SCOPE_REVOKED" || unit.normalized_facts.is_some() {
        return Err(err("REVOCATION_SCOPE_MISMATCH"));
    }
    let mut predecessor = unit.snapshot.clone();
    predecessor.reference.journal_seq = predecessor
        .reference
        .journal_seq
        .checked_sub(1)
        .filter(|sequence| *sequence != 0)
        .ok_or_else(|| err("REVOCATION_FLOOR_MISMATCH"))?;
    Ok(predecessor)
}

fn projected_floor(unit: &Unit, cursor: &Cursor, topic_id: &str) -> JournalRecoveryFloor {
    JournalRecoveryFloor {
        reference: unit.snapshot.reference.clone(),
        kind: unit.kind.clone(),
        source: unit.snapshot.source.clone(),
        history_gaps: unit.snapshot.history_gaps.clone(),
        history_gap_archive: unit.snapshot.history_gap_archive.clone(),
        topic_id: topic_id.to_owned(),
        next_offset: cursor.offset,
    }
}

impl Writer {
    pub(crate) async fn open(
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        chain: &Chain,
        previous: Option<SnapshotRef>,
        pending: Option<Unit>,
        archived_gap_floor: Option<(SnapshotRef, Cursor)>,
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
                let mut producer = KafkaProducer::open_with_connection(
                    &connection,
                    topic,
                    &format!("xone.canonical.{}", ch.key),
                    k.chunk_bytes,
                    config.config.journal.max_payload_bytes,
                    timeout,
                )?;
                let topic_id = producer.observe_topic_id()?;
                let max_bytes = config.config.journal.max_payload_bytes;
                let warm = mirror_store.ok_or_else(|| err("STANDBY_PENDING")).and_then(|store| {
                    // The optimisation gets one shared deadline. The fallback
                    // retains its original independent full-tail budget.
                    let deadline = Instant::now() + (timeout / 4).min(Duration::from_secs(2));
                    let anchor = read_warm_anchor(&store, &ch, topic, max_bytes, config.config.baseline_age_ms(&ch.key))
                        .map_err(|_| err("STANDBY_ANCHOR_READ"))?
                        .ok_or_else(|| err("STANDBY_ANCHOR_UNAVAILABLE"))?;
                    if anchor.unit.snapshot.reference.writer_epoch >= replay_lease.writer_epoch {
                        return Err(err("STANDBY_ANCHOR_EPOCH"));
                    }
                    let latest = owner_replay_from_anchor_with_topic_id(
                        &connection, topic, &anchor, max_bytes, k.max_tail_records, deadline, Some(&topic_id),
                    )?;
                    if !warm_floor_is_current(&replay_lease, replay_previous.as_ref(), &latest.unit.snapshot.reference) {
                        return Err(err("STANDBY_STALE_FLOOR"));
                    }
                    let position = anchor.position.ok_or_else(|| err("STANDBY_ANCHOR_UNAVAILABLE"))?;
                    Ok((latest, (anchor.cursor.offset, position.begin_offset)))
                });
                let (replay, scan) = match warm {
                    Ok((latest, offsets)) => (
                        OwnerTailReplay { latest: Some(latest), matched: None, fully_clipped: false },
                        Ok(offsets),
                    ),
                    Err(error) => {
                        let fallback = warm_fallback(error)?;
                        let replay = owner_replay_tail_with_topic_id(
                            &connection, topic, max_bytes, k.max_tail_records, timeout, prepared_sequence, Some(&topic_id),
                        )?;
                        (replay, Err(fallback))
                    }
                };
                producer.observe_topic_id()?;
                Ok::<_, xone_domain::Error>((producer, replay, scan, topic_id))
            })
            .await
            .map_err(|_| err("KAFKA_INIT_TASK"))?;
            let (producer, replay, scan, topic_id) = opened?;
            let OwnerTailReplay {
                latest,
                matched,
                fully_clipped,
            } = replay;
            let topic = cfg.config.journal.kafka.topics.get(&chain.key)
                .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
            let (producer, expired_floor) = if fully_clipped && previous.is_none()
                && pending.is_none() && lease.journal_seq != 0
            {
                let proof = tokio::time::timeout(budget, async {
                    pg.bind_journal_topic(&lease, topic, &topic_id, false).await?;
                    pg.journal_recovery_floor(&lease, topic, &topic_id).await?
                        .ok_or_else(|| err("JOURNAL_COMMITTED_FLOOR_MISSING"))
                }).await.map_err(|_| err("CONTROL_DEADLINE"))??;
                let next_offset = proof.next_offset;
                let fenced = tokio::task::spawn_blocking(move || {
                    producer.verify_fully_expired_floor(next_offset)?;
                    Ok::<_, xone_domain::Error>(producer)
                }).await.map_err(|_| err("KAFKA_INIT_TASK"))??;
                let unchanged = tokio::time::timeout(budget, pg.journal_recovery_floor(&lease, topic, &topic_id))
                    .await.map_err(|_| err("CONTROL_DEADLINE"))??;
                if unchanged.as_ref() != Some(&proof) {
                    return Err(err("JOURNAL_COMMITTED_FLOOR_CONFLICT"));
                }
                let position = Cursor {
                    topic: topic.clone(),
                    partition: 0,
                    offset: proof.next_offset,
                };
                (fenced, Some((proof, position)))
            } else {
                (producer, None)
            };
            if let Some(archived) = &archived_gap_floor {
                check_restored_gap_floor(
                    archived,
                    latest
                        .as_ref()
                        .map(|row| (&row.unit.snapshot.reference, &row.cursor)),
                    expired_floor.as_ref(),
                )?;
            }
            let latest_progress = latest.as_ref().map(|row| (row.unit.snapshot.reference.journal_seq, row.cursor.offset));
            let (floor, pending, latest_current_assignment) = tokio::time::timeout(budget, async {
                if scan.is_ok() {
                    pg.check(&lease, 0).await?;
                }
                if let Some(reference) = previous.as_ref().filter(|r| r.journal_seq != 0) {
                    pg.check_journal_assignment(&lease, reference).await?;
                }
                let latest_reference = latest.as_ref().map(|row| &row.unit.snapshot.reference);
                let latest_current_assignment = match latest_reference {
                    Some(reference) => pg.check_journal_assignment(&lease, reference).await?,
                    None => false,
                };
                // PG can allocate a generation before Kafka commits, and Kafka can
                // commit before PG projects the sequence. Compare PG's committed
                // sequence and the exact local commitment before any recovery write.
                let floor = if let Some((floor, _)) = &expired_floor {
                    Some(floor.reference.clone())
                } else {
                    let floor = recovery_journal_floor(
                        lease.journal_seq,
                        previous.as_ref(),
                        latest_reference,
                        fully_clipped,
                        pending.is_some(),
                    )?.cloned();
                    let allow_initialize = may_bind_journal_topic(
                        lease.journal_seq,
                        previous.as_ref(),
                        latest_reference,
                        fully_clipped,
                        pending.is_some(),
                    );
                    pg.bind_journal_topic(&lease, topic, &topic_id, allow_initialize).await?;
                    floor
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
                Ok::<_, xone_domain::Error>((floor, pending, latest_current_assignment))
            })
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))??;
            let observed_floor = latest
                .as_ref()
                .filter(|row| floor.as_ref() == Some(&row.unit.snapshot.reference));
            let floor_evidence = observed_floor.map(|row| {
                let snapshot = &row.unit.snapshot;
                (
                    snapshot.source.clone(),
                    snapshot.history_gaps.clone(),
                    snapshot.history_gap_archive.clone(),
                )
            }).or_else(|| expired_floor.as_ref().map(|(row, _)| (
                row.source.clone(), row.history_gaps.clone(), row.history_gap_archive.clone(),
            )));
            let opened_gap_archive = observed_floor
                .filter(|row| {
                    latest_current_assignment
                        && matches!(
                            row.unit.kind.as_str(),
                            BASELINE | BLOCK | "ONLINE_SCOPE_REVOKED"
                        )
                })
                .and_then(|row| {
                    let snapshot = &row.unit.snapshot;
                    snapshot.history_gap_archive.as_ref().map(|archive| {
                        (snapshot.reference.clone(), row.cursor.clone(), archive.clone())
                    })
                }).or_else(|| expired_floor.as_ref().and_then(|(row, position)| {
                    if row.reference.owner_service != lease.owner_service
                        || row.reference.owner_assignment_version != lease.assignment
                    {
                        return None;
                    }
                    row.history_gap_archive.as_ref().map(|archive| (
                        row.reference.clone(),
                        position.clone(),
                        archive.clone(),
                    ))
                }));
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
                        if p.kind == "ONLINE_SCOPE_REVOKED" && lease.journal_seq < actual.reference.journal_seq {
                            let predecessor = revocation_predecessor(&p)?;
                            if previous.as_ref() != Some(&predecessor.reference)
                                || floor.as_ref() != Some(&actual.reference)
                            {
                                return Err(err("REVOCATION_FLOOR_CONFLICT"));
                            }
                            // Kafka committed before the previous owner could project the
                            // sequence. Use the proven cursor without a second Kafka write.
                            let projected = projected_floor(&proof.unit, &proof.cursor, &topic_id);
                            tokio::time::timeout(budget, pg.project_revocation(&lease, &predecessor.reference, topic, &projected))
                                .await
                                .map_err(|_| err("CONTROL_DEADLINE"))??;
                        }
                        recovery = Some(proof.cursor.clone());
                    }
                }
                if recovery.is_none() && p.kind == "ONLINE_SCOPE_REVOKED" {
                    if let Some(actual) = latest.map(|row| row.unit) {
                        let predecessor = revocation_predecessor(&p)?;
                        // Either live kind can be revoked. The entire snapshot,
                        // including its Bank evidence, must still match exactly.
                        if predecessor == actual.snapshot && matches!(actual.kind.as_str(), BASELINE | BLOCK)
                            && actual.normalized_facts.is_none()
                        {
                            // Recover the exact immutable intent under the newly acquired lease
                            // and Kafka transactional fence. Its original reference must match
                            // the committed predecessor; it is not a new old-writer proposal.
                            retry = Some((p, actual.snapshot));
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
                checkpoint_notice: None,
                producer: Some(producer),
                topic_id,
                floor,
                floor_evidence,
                opened_gap_archive,
                takeover: true,
                renewed: acquire_started,
            };
            if let Some((intent, predecessor)) = retry {
                recovery = Some(writer.publish_revocation(pg, cfg, intent, &predecessor).await?);
            }
            if let (Some(standby), Some((journal_seq, offset))) = (standby, latest_progress) {
                match scan {
                    Ok((anchor_offset, scan_start)) => standby.logger.event("info", "standby_takeover_anchor_verified", json!({
                        "chain_key": chain.key, "anchor_offset": anchor_offset, "journal_seq": journal_seq,
                        "offset": offset, "scan_start": scan_start,
                    })),
                    Err((stage, reason)) => standby.logger.event("info", "standby_takeover_full_tail", json!({
                        "chain_key": chain.key, "journal_seq": journal_seq, "offset": offset,
                        "fallback_stage": stage, "fallback_reason": reason,
                    })),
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
        let mut floor = self.floor.clone().unwrap_or_else(|| {
            // An attested empty origin has no previous snapshot. The actual
            // first candidate is available once scope decoding is complete.
            let mut origin = snapshot.reference.clone();
            origin.writer_epoch = 0;
            origin.online_generation = 0;
            origin.journal_seq = 0;
            origin
        });
        if !self.takeover {
            floor.writer_epoch = 0;
        }
        if snapshot.reference.canonical_epoch > floor.canonical_epoch {
            floor.canonical_epoch = snapshot.reference.canonical_epoch;
        }
        if snapshot.reference.block.chain_key != self.lease.chain {
            return Err(err("JOURNAL_CHAIN_MISMATCH"));
        }
        let stamp = BaselineStamp::preview(&self.lease, &floor)?;
        let topic = cfg
            .config
            .journal
            .kafka
            .topics
            .get(&self.lease.chain)
            .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
        {
            let mut proposed = snapshot.clone();
            proposed.reference.writer_epoch = stamp.writer_epoch;
            proposed.reference.online_generation = stamp.generation;
            proposed.reference.canonical_epoch = stamp.canonical_epoch;
            proposed.reference.journal_seq = stamp.journal_seq + 1;
            proposed.validate(&self.lease.owner_service, self.lease.assignment)?;
            check_baseline_capacity(&proposed, topic, cfg.config.journal.max_payload_bytes)?;
        }
        let lease = tokio::time::timeout(
            Duration::from_millis(cfg.config.control.renewal_ms),
            pg.allocate_baseline_checked(&self.lease, &floor, &stamp),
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
        self.floor.as_ref()
    }

    pub(super) fn block_head(&self) -> Head<'_> {
        Head {
            floor: self.committed_floor(),
            evidence: self.committed_floor_evidence(),
            takeover: self.takeover || self.producer.is_none(),
            lease: Some(&self.lease),
        }
    }

    pub(super) fn stamp_block(
        &self,
        cfg: &ConfigSnapshot,
        predecessor: &SnapshotRef,
        snapshot: &mut Snapshot,
    ) -> Result<()> {
        block_commit::stamp(snapshot, predecessor)?;
        let topic = self.check_block(cfg, predecessor, snapshot)?;
        snapshot.validate(&self.lease.owner_service, self.lease.assignment)?;
        check_block_capacity(snapshot, topic, cfg.config.journal.max_payload_bytes)
    }

    fn check_block<'a>(
        &self,
        cfg: &'a ConfigSnapshot,
        predecessor: &SnapshotRef,
        snapshot: &Snapshot,
    ) -> Result<&'a str> {
        if !cfg.config.service.solana_block_commits || self.takeover
            || self.committed_floor() != Some(predecessor)
            || snapshot.reference.schema_version != predecessor.schema_version
            || self.committed_floor_evidence().is_none_or(|(source, gaps, archive)| {
                snapshot.source.is_empty() || snapshot.source == source
                    || snapshot.history_gaps != gaps || snapshot.history_gap_archive.as_ref() != archive
            })
        {
            return Err(err("CONTROL_COMMIT_FENCE_MISMATCH"));
        }
        let topic = cfg.config.journal.kafka.topics.get(&self.lease.chain)
            .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
        Postgres::validate_block_predecessor(
            &self.lease, predecessor, &snapshot.reference, topic, &self.topic_id,
        )?;
        Ok(topic)
    }

    pub(super) fn committed_floor_evidence(&self) -> Option<(&str, &[Gap], Option<&HistoryGapArchiveRef>)> {
        self.floor_evidence
            .as_ref()
            .map(|(source, gaps, archive)| (source.as_str(), gaps.as_slice(), archive.as_ref()))
    }

    pub(super) fn take_opened_gap_archive(
        &mut self,
    ) -> Option<(SnapshotRef, Cursor, HistoryGapArchiveRef)> {
        self.opened_gap_archive.take()
    }

    pub fn revocation(&self, old: &Snapshot) -> Result<Unit> {
        if self.floor.as_ref() != Some(&old.reference)
            || old.reference.writer_epoch != self.lease.writer_epoch
        {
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
        self.publish_guarded(pg, cfg, unit, |_| Ok(()), |_| Ok(())).await
    }

    pub(super) async fn publish_guarded(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
        gate: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
        ready: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
    ) -> Result<Cursor> {
        let reference = &unit.snapshot.reference;
        if reference.writer_epoch != self.lease.writer_epoch || unit.kind != BASELINE {
            return Err(err("CONTROL_COMMIT_FENCE_MISMATCH"));
        }
        self.publish_unit(pg, cfg, unit, Publication::Baseline, gate, ready).await
    }

    pub(super) async fn publish_block_guarded(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
        predecessor: SnapshotRef,
        gate: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
        ready: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
    ) -> Result<Cursor> {
        if unit.kind != BLOCK || unit.normalized_facts.is_some() {
            return Err(err("CONTROL_COMMIT_FENCE_MISMATCH"));
        }
        self.check_block(cfg, &predecessor, &unit.snapshot)?;
        self.publish_unit(pg, cfg, unit, Publication::Block(predecessor), gate, ready).await
    }

    pub(super) async fn publish_revocation(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
        predecessor: &Snapshot,
    ) -> Result<Cursor> {
        if self.floor.as_ref() != Some(&predecessor.reference)
            || (!self.takeover && predecessor.reference.writer_epoch != self.lease.writer_epoch)
            || revocation_predecessor(&unit)? != *predecessor
        {
            return Err(err("REVOCATION_FLOOR_MISMATCH"));
        }
        self.publish_unit(pg, cfg, unit, Publication::Revocation(predecessor.reference.clone()), |_| Ok(()), |_| Ok(()))
            .await
    }

    async fn publish_unit(
        &mut self,
        pg: &Postgres,
        cfg: &Arc<ConfigSnapshot>,
        unit: Unit,
        publication: Publication,
        gate: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
        ready: impl Fn(&Snapshot) -> Result<()> + Send + 'static,
    ) -> Result<Cursor> {
        let mut producer = self
            .producer
            .take()
            .ok_or_else(|| err("KAFKA_SESSION_SEALED"))?;
        let handle = tokio::runtime::Handle::current();
        let control = pg.clone();
        let lease = self.lease.clone();
        let config = cfg.clone();
        let work_unit = unit.clone();
        let fence = publication.clone();
        let topic_id = self.topic_id.clone();
        let notice = self.checkpoint_notice.take();
        let (producer, result) = tokio::task::spawn_blocking(move || {
            let result = producer.publish_with_checkpoint(&work_unit, notice.as_ref(), || {
                // Catalog and persisted state validation can block on storage.
                // Check the PG fence after that work on both Kafka callbacks.
                gate(&work_unit.snapshot)?;
                let started = Instant::now();
                let budget = Duration::from_millis(config.config.control.renewal_ms);
                handle.block_on(async {
                    tokio::time::timeout(
                        budget,
                        async {
                            let remaining = config.config.control.min_commit_remaining_ms;
                            let next = &work_unit.snapshot.reference;
                            match &fence {
                                Publication::Block(old) => {
                                    let topic = config.config.journal.kafka.topics.get(&lease.chain)
                                        .ok_or_else(|| err("KAFKA_TOPIC_CONFIG"))?;
                                    check_block_fences(
                                        control.check_block_predecessor(&lease, old, next, topic, &topic_id),
                                        &config,
                                        |margin| control.check_owner_fence(&lease, next, margin),
                                    ).await
                                }
                                Publication::Revocation(old) => control.check_revocation_authority(&lease, old, remaining).await,
                                Publication::Baseline => control.check_owner_fence(&lease, next, remaining).await,
                            }
                        },
                    )
                    .await
                    .map_err(|_| err("CONTROL_DEADLINE"))?
                })?;
                // Only cancellation and clock checks may follow the fence.
                ready(&work_unit.snapshot)?;
                if started.elapsed() >= budget {
                    return Err(err("CONTROL_DEADLINE"));
                }
                Ok(())
            });
            (producer, result)
        })
        .await
        .map_err(|_| err("KAFKA_PUBLISH_TASK"))?;
        // A failed or cancelled block leaves this session sealed. Only
        // Writer::open can establish the committed tail under a new fence.
        let budget = Duration::from_millis(cfg.config.control.renewal_ms);
        let mut restored = None;
        let published = publish_with_producer(
            &mut restored,
            producer,
            &publication,
            result,
            |delivery| async {
                self.finish_publication(unit, delivery, budget, async |lease, topic, projected| {
                    match &publication {
                        Publication::Block(old) => pg.project_block_committed(lease, old, topic, projected).await.map(Some),
                        Publication::Revocation(old) => {
                            pg.project_revocation(lease, old, topic, projected).await?;
                            Ok(None)
                        }
                        Publication::Baseline => {
                            pg.project_committed(lease, topic, projected).await?;
                            Ok(None)
                        }
                    }
                }).await
            },
        ).await;
        self.producer = restored;
        let cursor = published?;
        Ok(cursor)
    }

    async fn finish_publication(
        &mut self,
        unit: Unit,
        delivery: Result<Cursor>,
        budget: Duration,
        project: impl AsyncFnOnce(&Lease, &str, &JournalRecoveryFloor) -> Result<Option<Lease>>,
    ) -> Result<Cursor> {
        let cursor = delivery?;
        let projected = projected_floor(&unit, &cursor, &self.topic_id);
        let result = tokio::time::timeout(budget, project(&self.lease, &cursor.topic, &projected))
            .await
            .map_err(|_| err("CONTROL_DEADLINE"))?;
        self.install_projection(unit, result)?;
        Ok(cursor)
    }

    fn install_projection(&mut self, unit: Unit, projection: Result<Option<Lease>>) -> Result<()> {
        match projection? {
            Some(lease) => self.lease = lease,
            None if unit.kind == BLOCK => return Err(err("CONTROL_BLOCK_PROJECTION_REQUIRED")),
            // The general projection returns () and the allocated baseline
            // lease still names its predecessor until this point.
            None => self.lease.journal_seq = unit.snapshot.reference.journal_seq,
        }
        self.floor = Some(unit.snapshot.reference);
        self.floor_evidence = Some((unit.snapshot.source, unit.snapshot.history_gaps, unit.snapshot.history_gap_archive));
        Ok(())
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

#[cfg(test)]
#[path = "session_block_commit_tests.rs"]
mod block_commit_tests;

#[test]
fn warm_replay_diagnostics_are_bounded_and_topic_replacement_is_fatal() {
    for (code, stage, reason) in [
        ("STANDBY_ANCHOR_READ", "anchor_read", "READ_OR_VALIDATION_FAILED"),
        ("KAFKA_TOPIC_ID_DEADLINE", "anchor_replay", "TOPIC_ID_DEADLINE"),
        ("KAFKA_WARM_ANCHOR_CONFLICT", "anchor_replay", "ANCHOR_CONFLICT"),
        ("KAFKA_TAIL_FETCH:dynamic-details", "anchor_replay", "REPLAY_FAILED"),
    ] {
        assert_eq!(warm_fallback(err(code)).unwrap(), (stage, reason));
    }
    assert_eq!(
        warm_fallback(err("KAFKA_TOPIC_ID_CHANGED")).unwrap_err().0,
        "KAFKA_TOPIC_ID_CHANGED"
    );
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

#[test]
fn full_tail_must_cover_committed_watermarks_and_equal_local_reference() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut local = snapshot.reference;
    local.journal_seq = 12;
    let mut tail = local.clone();
    tail.journal_seq = 11;
    assert_eq!(
        recovery_journal_floor(12, None, Some(&tail), false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_CONFLICT"
    );
    assert_eq!(
        recovery_journal_floor(11, Some(&local), Some(&tail), false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_CONFLICT"
    );

    tail.journal_seq = local.journal_seq;
    tail.block.timestamp_ms += 1;
    assert_eq!(
        recovery_journal_floor(12, Some(&local), Some(&tail), false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_CONFLICT"
    );
    assert_eq!(
        recovery_journal_floor(12, Some(&local), Some(&local), false, false).unwrap(),
        Some(&local)
    );

    // The broker commit may survive a crash before PG projects it.
    tail = local.clone();
    tail.journal_seq += 1;
    tail.online_generation += 1;
    assert_eq!(
        recovery_journal_floor(12, Some(&local), Some(&tail), false, true).unwrap(),
        Some(&tail)
    );
    tail.online_generation = local.online_generation - 1;
    assert_eq!(
        recovery_journal_floor(12, Some(&local), Some(&tail), false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_CONFLICT"
    );
}

#[test]
fn empty_tail_startup_distinguishes_retention_from_an_unwritten_origin() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let mut local = snapshot.reference;
    local.journal_seq = 12;
    assert_eq!(
        recovery_journal_floor(12, None, None, false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(13, Some(&local), None, true, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(11, Some(&local), None, true, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(12, Some(&local), None, true, false).unwrap(),
        Some(&local)
    );
    assert_eq!(
        recovery_journal_floor(12, Some(&local), None, false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(12, Some(&local), None, true, true)
            .unwrap_err()
            .0,
        "JOURNAL_PENDING_COMMIT_UNPROVEN"
    );

    local.journal_seq = 0;
    assert_eq!(
        recovery_journal_floor(12, Some(&local), None, false, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(0, Some(&local), None, true, false)
            .unwrap_err()
            .0,
        "JOURNAL_COMMITTED_FLOOR_MISSING"
    );
    assert_eq!(
        recovery_journal_floor(0, Some(&local), None, true, true)
            .unwrap_err()
            .0,
        "JOURNAL_PENDING_COMMIT_UNPROVEN"
    );
    assert_eq!(
        recovery_journal_floor(0, Some(&local), None, false, true).unwrap(),
        None
    );
    assert_eq!(recovery_journal_floor(0, None, None, false, false).unwrap(), None);
}

#[test]
fn restored_gap_floor_requires_a_matching_or_later_retained_commit() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let reference = snapshot.reference;
    let cursor = Cursor {
        topic: "canonical".into(),
        partition: 0,
        offset: 5,
    };
    let archive = (reference.clone(), cursor.clone());
    assert!(check_restored_gap_floor(&archive, Some((&reference, &cursor)), None).is_ok());

    let mut later = reference.clone();
    later.journal_seq += 1;
    let later_cursor = Cursor {
        offset: cursor.offset + 1,
        ..cursor.clone()
    };
    assert!(check_restored_gap_floor(&archive, Some((&later, &later_cursor)), None).is_ok());
    let newer_archive = (later.clone(), later_cursor.clone());
    for tail in [
        None,
        Some((&reference, &cursor)),
        Some((&later, &cursor)),
    ] {
        assert_eq!(
            check_restored_gap_floor(&newer_archive, tail, None).unwrap_err().0,
            "HISTORY_GAP_ARCHIVE_JOURNAL_CONFLICT"
        );
    }
    assert!(check_restored_gap_floor(&archive, Some((&later, &cursor)), None).is_err());
}

#[test]
fn restored_gap_floor_accepts_verified_expired_commit_at_exact_position() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let cursor = Cursor {
        topic: "canonical".into(),
        partition: 0,
        offset: 5,
    };
    let floor = JournalRecoveryFloor {
        reference: snapshot.reference,
        kind: "ONLINE_BASELINE_COMMIT".into(),
        source: snapshot.source,
        history_gaps: snapshot.history_gaps,
        history_gap_archive: snapshot.history_gap_archive,
        topic_id: "01000000000000000000000000000000".into(),
        next_offset: cursor.offset,
    };
    let archive = (floor.reference.clone(), cursor.clone());
    let verified = (floor, cursor.clone());
    assert!(check_restored_gap_floor(&archive, None, Some(&verified)).is_ok());

    let mut conflicting_reference = archive.0.clone();
    conflicting_reference.block.hash.push('0');
    let mismatches = [
        (conflicting_reference, cursor.clone()),
        (
            archive.0.clone(),
            Cursor { topic: "other".into(), ..cursor.clone() },
        ),
        (
            archive.0.clone(),
            Cursor { partition: 1, ..cursor.clone() },
        ),
        (
            archive.0.clone(),
            Cursor { offset: cursor.offset + 1, ..cursor },
        ),
    ];
    for mismatch in mismatches {
        assert_eq!(
            check_restored_gap_floor(&mismatch, None, Some(&verified)).unwrap_err().0,
            "HISTORY_GAP_ARCHIVE_JOURNAL_CONFLICT"
        );
    }
}

#[test]
fn topic_binding_initialization_requires_an_empty_origin_or_exact_durable_tail() {
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    let durable = snapshot.reference;
    let mut initial = durable.clone();
    initial.journal_seq = 0;
    assert!(may_bind_journal_topic(
        0,
        Some(&initial),
        None,
        false,
        false
    ));
    assert!(!may_bind_journal_topic(
        0,
        Some(&initial),
        None,
        false,
        true
    ));
    assert!(!may_bind_journal_topic(
        0,
        Some(&initial),
        None,
        true,
        false
    ));
    assert!(!may_bind_journal_topic(
        durable.journal_seq,
        Some(&durable),
        None,
        true,
        false,
    ));
    assert!(may_bind_journal_topic(
        durable.journal_seq,
        Some(&durable),
        Some(&durable),
        false,
        true,
    ));
    assert!(!may_bind_journal_topic(
        durable.journal_seq,
        None,
        Some(&durable),
        false,
        false,
    ));
    let mut ahead = durable.clone();
    ahead.journal_seq += 1;
    assert!(!may_bind_journal_topic(
        durable.journal_seq,
        Some(&durable),
        Some(&ahead),
        false,
        false,
    ));
}
