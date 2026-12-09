//! Read-only preflight for a separately registered Yellowstone session.
use super::{
    normal_stream::{read_optional_token, SourceRegistration},
    Parser,
};
use crate::{
    bank_manifest::{AdmittedCatalog, BankManifest, VerifiedManifest},
    rpc,
    stream::{
        project_uncommitted_yellowstone, Admission, BankId, CommittedBank, ProjectedEvent,
        RawFrame, SkippedRangeProof, SourceSession, StreamAssembler, StreamLimits,
        YellowstoneEvent,
    },
    yellowstone::{Subscription, TransportConfig},
};
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    mem::size_of,
    sync::Arc,
    time::Duration,
};
use tokio::time::{self, Instant, MissedTickBehavior};
use xone_config::{Chain, YellowstoneConfig, YellowstoneSourceConfig};
use xone_domain::{err, hash, BlockRef, Result, SnapshotRef};
use xone_observability::now_ms;

pub(super) struct PrewarmedScope {
    pub session_id: String,
    pub subscription: Subscription,
    pub registration: SourceRegistration,
    pub frames: VecDeque<RawFrame>,
    pub previous: SnapshotRef,
    pub catalog_identity: String,
    pub pool_ids: Vec<String>,
    pub first_bank: BlockRef,
    /// The authenticated parent and source manifest survive the preflight.
    /// Decoded native writes were consumed by the isolated assembler. The
    /// normal session reloads the manifest and ACKs every raw frame itself.
    pub first_proof: VerifiedManifest,
}

impl Parser {
    pub(super) async fn prewarm_scope(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        source: &YellowstoneSourceConfig,
        target: Chain,
        catalog: AdmittedCatalog,
        previous: SnapshotRef,
        session_id: String,
    ) -> Result<PrewarmedScope> {
        cfg.validate()?;
        self.validate_admitted_catalog(chain, &catalog)?;
        let pool_ids = check_target(chain, &target, &catalog, &previous)?;
        if !cfg.has_source(&source.source_id)
            || session_id.is_empty()
            || session_id.len() > 128
            || !session_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err(err("STREAM_PREWARM_SESSION"));
        }
        let directory = self.config.resolve(&source.manifest_directory);
        if directory
            .join(format!("{session_id}.request"))
            .try_exists()
            .map_err(|_| err("NATIVE_SOURCE_REQUEST_IO"))?
        {
            return Err(err("STREAM_PREWARM_SESSION"));
        }
        let from = previous
            .block
            .number_or_slot
            .checked_add(1)
            .ok_or_else(|| err("STREAM_SLOT_OVERFLOW"))?;
        let limits = StreamLimits {
            max_bytes: cfg.max_stream_bytes.min(cfg.max_wal_bytes),
            max_slots: cfg.max_stream_slots,
            max_updates: cfg.max_stream_updates,
        };
        let max_frames = cfg
            .max_replay_records
            .min(cfg.max_stream_updates)
            .min(cfg.max_wal_records);
        let deadline = Instant::now()
            + Duration::from_millis(
                cfg.connect_timeout_ms
                    .saturating_add(cfg.idle_timeout_ms)
                    .min(10_000),
            );
        let transport = TransportConfig {
            endpoint: source.endpoint.clone(),
            source_id: source.source_id.clone(),
            connect_timeout_ms: cfg.connect_timeout_ms,
            idle_timeout_ms: cfg.idle_timeout_ms,
            max_frame_bytes: cfg.max_frame_bytes,
            allow_loopback_plaintext: source.allow_loopback_plaintext,
        };
        let mut registration = None;
        let identity = catalog.identity()?;
        let token = read_optional_token(self, source)?;
        let mut subscription = time::timeout_at(
            deadline,
            Subscription::connect_finalized_registered(
                transport,
                session_id.clone(),
                token.as_deref(),
                Some(from),
                |effective_from| {
                    if effective_from != Some(from) {
                        return Err(err("STREAM_PREWARM_REPLAY_EXPIRED"));
                    }
                    registration = Some(SourceRegistration::open(
                        self,
                        &target,
                        source,
                        (&catalog, &identity),
                        &session_id,
                        effective_from,
                    )?);
                    Ok(())
                },
            ),
        )
        .await
        .map_err(|_| err("STREAM_PREWARM_DEADLINE"))??;
        within_deadline(deadline)?;
        let mut registration = registration.ok_or_else(|| err("NATIVE_SOURCE_REQUEST_IO"))?;
        let manifest_inputs = Arc::new((cfg.clone(), target, catalog));
        let source_session = SourceSession {
            source_id: source.source_id.clone(),
            session_id: session_id.clone(),
        };
        let mut frames = VecDeque::new();
        let mut frame_bytes = 0usize;
        let mut bank_id: Option<BankId> = None;
        let mut latest_bankless_slot = previous.block.number_or_slot;
        let mut candidate: Option<FirstBank> = None;
        let mut poll = time::interval(Duration::from_millis(50));
        poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let (bank, first_proof) = loop {
            tokio::select! {
                biased;
                _ = time::sleep_until(deadline) => return Err(err("STREAM_PREWARM_DEADLINE")),
                _ = poll.tick() => {
                    registration.refresh()?;
                    if let Some(id) = bank_id.as_ref().filter(|_| candidate.is_none()) {
                        let path = directory.join(format!("{}-{}-{}.json", session_id, id.slot, id.bank_id));
                        let inputs = Arc::clone(&manifest_inputs);
                        let native_session = source_session.clone();
                        let id = id.clone();
                        let retention_pin = registration.retention_pin();
                        let read = tokio::task::spawn_blocking(move || {
                            let _retention_pin = retention_pin;
                            let (cfg, target, catalog) = inputs.as_ref();
                            BankManifest::load_live(&path, cfg, target, catalog, &native_session, &id)
                        });
                        let proof = match time::timeout_at(deadline, read).await
                            .map_err(|_| err("STREAM_PREWARM_DEADLINE"))?
                            .map_err(|_| err("STREAM_PREWARM_MANIFEST_READ"))?
                        {
                            Ok(proof) => proof,
                            Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => continue,
                            Err(error) => return Err(error),
                        };
                        within_deadline(deadline)?;
                        let mut initial = FirstBank::new(proof, &previous.block, limits, frame_bytes)?;
                        for frame in &frames {
                            within_deadline(deadline)?;
                            let event = project_uncommitted_yellowstone(frame, limits)?;
                            initial.admit(frame, event, limits, frame_bytes)?;
                        }
                        candidate = Some(initial);
                    }
                }
                received = subscription.receive_raw_frame() => {
                    let frame = received?;
                    within_deadline(deadline)?;
                    if frame.source != source_session || frame.sequence != frames.len() as u64 + 1 {
                        return Err(err("STREAM_PREWARM_SESSION"));
                    }
                    if frames.len() >= max_frames {
                        return Err(err("STREAM_PREWARM_FRAME_LIMIT"));
                    }
                    frame_bytes = frame_bytes.checked_add(frame_charge(&frame)?)
                        .filter(|bytes| *bytes <= limits.max_bytes)
                        .ok_or_else(|| err("STREAM_PREWARM_BYTE_LIMIT"))?;
                    let event = project_uncommitted_yellowstone(&frame, limits)?;
                    if let Some(id) = event.bank() {
                        if id.slot < from || id.slot - from >= cfg.max_replay_slots
                            || id.slot < latest_bankless_slot
                            || bank_id.as_ref().is_some_and(|known| known != id)
                        {
                            return Err(err("STREAM_PREWARM_BANK_BOUNDARY"));
                        }
                        bank_id.get_or_insert_with(|| id.clone());
                    } else if let YellowstoneEvent::BanklessSlot { slot, .. } = &event {
                        if *slot < from || *slot - from >= cfg.max_replay_slots
                            || bank_id.as_ref().is_some_and(|id| *slot > id.slot)
                        {
                            return Err(err("STREAM_PREWARM_BANK_BOUNDARY"));
                        }
                        latest_bankless_slot = latest_bankless_slot.max(*slot);
                    }
                    subscription.respond_to_uncommitted_ping(&frame)?;
                    if let Some(candidate) = &mut candidate {
                        candidate.admit(&frame, event, limits, frame_bytes)?;
                    }
                    frames.push_back(frame);
                }
            }
            if let Some(mut first) = candidate.take() {
                if let Some(bank) = first.assembler.commit_next()? {
                    first.assembler.finish_window()?;
                    within_deadline(deadline)?;
                    break (bank, first.proof);
                }
                candidate = Some(first);
            }
        };
        let timestamp_ms = first_proof.manifest.timestamp_ms;
        check_fresh(self, timestamp_ms)?;
        let snapshot = decode_child(
            chain,
            &manifest_inputs.1,
            &bank,
            &previous.block,
            timestamp_ms,
        )?;
        if !cfg.finalized_witness_rpc_urls.is_empty() {
            self.rpc
                .finalized_bank_witness(
                    &cfg.finalized_witness_rpc_urls,
                    &chain.genesis_hash,
                    &bank,
                    deadline.min(
                        Instant::now()
                            + Duration::from_millis(
                                cfg.connect_timeout_ms.min(cfg.idle_timeout_ms),
                            ),
                    ),
                )
                .await?;
        }
        within_deadline(deadline)?;
        check_fresh(self, timestamp_ms)?;
        Ok(PrewarmedScope {
            session_id,
            subscription,
            registration,
            frames,
            previous,
            catalog_identity: identity,
            pool_ids,
            first_bank: snapshot,
            first_proof,
        })
    }
}

struct FirstBank {
    assembler: StreamAssembler,
    proof: VerifiedManifest,
    proof_bytes: usize,
}

impl FirstBank {
    fn new(
        mut proof: VerifiedManifest,
        old: &BlockRef,
        limits: StreamLimits,
        frames: usize,
    ) -> Result<Self> {
        if proof.manifest.version < 2
            || proof.parent.anchor.bank.slot != old.number_or_slot
            || proof.parent.anchor.blockhash != old.hash
            || proof.manifest.timestamp_ms < old.timestamp_ms
        {
            return Err(err("STREAM_PREWARM_PARENT"));
        }
        let proof_bytes = proof.retained_bytes;
        let max_bytes = limits
            .max_bytes
            .checked_sub(frames)
            .and_then(|remaining| remaining.checked_sub(proof_bytes))
            .ok_or_else(|| err("STREAM_PREWARM_BYTE_LIMIT"))?;
        let mut assembler = StreamAssembler::new(StreamLimits {
            max_bytes,
            ..limits
        })?;
        // Replay admission is private. Generation 1 only initializes the
        // assembler's envelope and never denotes an owner or WAL generation.
        assembler.anchor_accounts(
            proof.parent.clone(),
            proof.parent_proof.clone(),
            1,
            proof.scope.clone(),
            1,
        )?;
        if !proof.manifest.skipped_slots.is_empty() {
            assembler.prove_skipped(SkippedRangeProof {
                source: proof.parent.source.clone(),
                parent: proof.parent.anchor.clone(),
                target: proof.manifest.bank.anchor(),
                skipped_slots: proof.manifest.skipped_slots.clone(),
            })?;
        }
        assembler.seal_native_versions(
            &proof.parent.source,
            std::mem::take(&mut proof.native_writes),
        )?;
        assembler.seal_accounts(&proof.parent.source, proof.completion.clone())?;
        Ok(Self {
            assembler,
            proof,
            proof_bytes,
        })
    }

    fn admit(
        &mut self,
        frame: &RawFrame,
        event: YellowstoneEvent,
        limits: StreamLimits,
        frames: usize,
    ) -> Result<()> {
        self.assembler.admit(
            ProjectedEvent {
                source: frame.source.clone(),
                sequence: frame.sequence,
                event,
            },
            Admission::Replay,
        )?;
        if self
            .assembler
            .usage()
            .bytes
            .checked_add(self.proof_bytes)
            .and_then(|bytes| bytes.checked_add(frames))
            .is_none_or(|bytes| bytes > limits.max_bytes)
        {
            return Err(err("STREAM_PREWARM_BYTE_LIMIT"));
        }
        Ok(())
    }
}

fn check_target(
    chain: &Chain,
    target: &Chain,
    catalog: &AdmittedCatalog,
    previous: &SnapshotRef,
) -> Result<Vec<String>> {
    if chain.key != target.key
        || chain.key != catalog.chain_key
        || chain.key != previous.block.chain_key
        || chain.genesis_hash != target.genesis_hash
        || chain.genesis_hash != catalog.genesis_hash
        || chain.owner_service != target.owner_service
        || chain.owner_service != previous.owner_service
        || chain.assignment_version != target.assignment_version
        || chain.assignment_version != previous.owner_assignment_version
        || target.solana_capture_execution_accounts != catalog.capture_execution_accounts
        || target.pools.is_empty()
    {
        return Err(err("STREAM_PREWARM_CATALOG"));
    }
    let admitted: BTreeMap<_, _> = catalog
        .pools
        .iter()
        .map(|pool| (pool.id.as_str(), pool))
        .collect();
    let mut seen = BTreeSet::new();
    for pool in &target.pools {
        let approved = admitted
            .get(pool.id.as_str())
            .ok_or_else(|| err("STREAM_PREWARM_CATALOG"))?;
        if !seen.insert(pool.id.as_str()) || hash(pool)? != hash(*approved)? {
            return Err(err("STREAM_PREWARM_CATALOG"));
        }
    }
    Ok(target.pools.iter().map(|pool| pool.id.clone()).collect())
}

fn decode_child(
    chain: &Chain,
    target: &Chain,
    bank: &CommittedBank,
    parent: &BlockRef,
    timestamp_ms: u64,
) -> Result<BlockRef> {
    let snapshot = rpc::snapshot_from_bank(target, bank, timestamp_ms)?;
    snapshot.validate(&chain.owner_service, chain.assignment_version)?;
    let child = snapshot.reference.block;
    if child.parent_hash != parent.hash
        || child.hash == parent.hash
        || bank.parent.bank.slot != parent.number_or_slot
    {
        return Err(err("STREAM_PREWARM_PARENT"));
    }
    Ok(child)
}

fn frame_charge(frame: &RawFrame) -> Result<usize> {
    frame
        .protobuf
        .capacity()
        .checked_add(frame.source.source_id.capacity())
        .and_then(|bytes| bytes.checked_add(frame.source.session_id.capacity()))
        .and_then(|bytes| bytes.checked_add(2 * size_of::<RawFrame>()))
        .ok_or_else(|| err("STREAM_PREWARM_BYTE_LIMIT"))
}

fn within_deadline(deadline: Instant) -> Result<()> {
    if Instant::now() >= deadline {
        return Err(err("STREAM_PREWARM_DEADLINE"));
    }
    Ok(())
}

fn check_fresh(parser: &Parser, timestamp_ms: u64) -> Result<()> {
    let now = now_ms();
    if timestamp_ms > now.saturating_add(30_000)
        || now.saturating_sub(timestamp_ms) > parser.config.config.startup.max_baseline_age_ms
    {
        return Err(err("BANK_MANIFEST_STALE"));
    }
    Ok(())
}
