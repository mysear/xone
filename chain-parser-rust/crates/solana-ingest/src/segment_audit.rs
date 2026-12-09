//! Offline verification of owner-sealed Yellowstone capture segments.
use crate::{
    bank_manifest::{AdmittedCatalog, BankManifest},
    owner_scope::NativeManifestRef,
    service::scope_transition::ScopeTransitionProof,
    stream::{
        account_fingerprint, bank_account_state, project_yellowstone, Admission, BankAccountState, BankId, CapturedFrame, CommittedBank,
        FrameWal, FrameWalLimits, ProjectedEvent, SkippedRangeProof, SourceSession,
        StreamAssembler, StreamLimits, WalCursor,
    },
    wal_segments::{self, ArchiveSessions},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    path::{Path, PathBuf},
};
use xone_bank_source::NativeTransactionWitness;
use xone_config::{Chain, ConfigSnapshot, YellowstoneConfig};
use xone_domain::{err, Result};

// The offline receipt cannot be passed to rotation as a live CommittedWal.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ArchivedCommit {
    chain: String,
    source_id: String,
    session_id: String,
    wal_generation: u64,
    cursor: WalCursor,
    bank: BankId,
    blockhash: String,
    commit_id: String,
    #[serde(default)]
    finalized_witness: Option<crate::rpc::FinalizedBankWitness>,
}

fn native_inventory(
    directory: &Path,
    refs: Vec<NativeManifestRef>,
) -> Result<BTreeMap<String, BTreeMap<BankId, NativeManifestRef>>> {
    let invalid = || err("WAL_NATIVE_MANIFEST_INVENTORY");
    let mut names = BTreeSet::new();
    let mut indexed = BTreeMap::<_, BTreeMap<_, _>>::new();
    for reference in refs {
        if reference.bytes == 0 || !names.insert(reference.filename.clone()) {
            return Err(invalid());
        }
        let (session, bank) = wal_segments::manifest_filename_key(&reference.filename)
            .ok_or_else(invalid)?;
        indexed
            .entry(session.to_owned())
            .or_default()
            .insert(bank, reference);
    }
    let files: BTreeSet<_> = std::fs::read_dir(directory)
        .map_err(|_| invalid())?
        .map(|entry| {
            entry
                .ok()
                .and_then(|file| file.file_name().into_string().ok())
                .ok_or_else(invalid)
        })
        .collect::<Result<_>>()?;
    if names.is_empty() || files != names {
        return Err(invalid());
    }
    Ok(indexed)
}

struct PendingBank {
    blockhash: String,
    sha256: String,
    version: u32,
    retained_bytes: usize,
    timestamp_ms: u64,
    pool_ids: Vec<String>,
    parent_state: Option<BankAccountState>,
    native_transactions: Option<NativeTransactionWitness>,
    scope_transition: Option<ScopeTransitionProof>,
}
#[derive(Serialize)]
struct ReplayedBank {
    bank: BankId,
    blockhash: String,
    parent_bank: BankId,
    parent_blockhash: String,
    source_id: String,
    session_id: String,
    wal_generation: u64,
    cursor: WalCursor,
    manifest_version: u32,
    manifest_sha256: String,
    catalog_identity: String,
    account_count: usize,
    account_version_count: usize,
    transaction_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_transactions: Option<NativeTransactionWitness>,
    #[serde(skip_serializing_if = "Option::is_none")]
    scope_transition: Option<ScopeTransitionProof>,
}

#[derive(Serialize)]
struct ArchivedAccountVersion {
    write_bank: BankId,
    write_version: u64,
    account_sha256: String,
    is_startup: bool,
    transaction_signature: Option<String>,
    account: Value,
}

#[derive(Serialize)]
struct ArchivedTransaction {
    index: u64,
    signature: String,
    failed: bool,
    error: Option<Value>,
    fee_lamports: u64,
    compute_units_consumed: Option<u64>,
    cost_units: Option<u64>,
    instruction_count: u64,
    inner_instruction_count: u64,
    transaction_sha256: String,
    metadata_sha256: String,
    projection_sha256: String,
}

#[derive(Serialize)]
struct ArchivedBankEvidence {
    bank: BankId,
    block: xone_domain::BlockRef,
    block_height: Option<u64>,
    parent_bank: BankId,
    manifest_sha256: String,
    cursor: WalCursor,
    source_id: String,
    session_id: String,
    wal_generation: u64,
    scope_hash: String,
    adapter_set_hash: String,
    pools: Vec<xone_domain::Pool>,
    accounts: BTreeMap<String, ArchivedAccountVersion>,
    transactions: Vec<ArchivedTransaction>,
    #[serde(skip_serializing_if = "Option::is_none")]
    native_transactions: Option<NativeTransactionWitness>,
}

fn materialize_bank(
    chain: &Chain,
    bank: &CommittedBank,
    proof: &PendingBank,
    record: &CapturedFrame,
    limits: StreamLimits,
    cancelled: &impl Fn() -> bool,
) -> Result<ArchivedBankEvidence> {
    let snapshot = crate::rpc::snapshot_from_archived_bank(chain, bank, proof.timestamp_ms)?;
    let accounts = bank
        .accounts
        .iter()
        .map(|(key, account)| {
            if cancelled() {
                return Err(err("WAL_ARCHIVED_BANK_DEADLINE"));
            }
            Ok((
                bs58::encode(key).into_string(),
                ArchivedAccountVersion {
                    write_bank: account.bank.clone(),
                    write_version: account.write_version,
                    account_sha256: hex::encode(account_fingerprint(account)),
                    is_startup: account.is_startup,
                    transaction_signature: account
                        .txn_signature
                        .map(|signature| bs58::encode(signature).into_string()),
                    account: crate::rpc::bank_account_value(account),
                },
            ))
        })
        .collect::<Result<BTreeMap<_, _>>>()?;
    let transactions = bank
        .transactions
        .iter()
        .map(|(&index, transaction)| {
            if cancelled() {
                return Err(err("WAL_ARCHIVED_BANK_DEADLINE"));
            }
            let (projection_sha256, error) =
                crate::stream::transaction_witness_projection(transaction, limits)?;
            Ok(ArchivedTransaction {
                index,
                signature: bs58::encode(transaction.signature).into_string(),
                failed: transaction.failed,
                error,
                fee_lamports: transaction.fee_lamports,
                compute_units_consumed: transaction.compute_units_consumed,
                cost_units: transaction.cost_units,
                instruction_count: transaction.instruction_count,
                inner_instruction_count: transaction.inner_instruction_count,
                transaction_sha256: hex::encode(Sha256::digest(&transaction.transaction)),
                metadata_sha256: hex::encode(Sha256::digest(&transaction.meta)),
                projection_sha256,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ArchivedBankEvidence {
        bank: bank.bank.clone(),
        block: snapshot.reference.block,
        block_height: bank.block_height,
        parent_bank: bank.parent.bank.clone(),
        manifest_sha256: proof.sha256.clone(),
        cursor: record.cursor.clone(),
        source_id: record.frame.source.source_id.clone(),
        session_id: record.frame.source.session_id.clone(),
        wal_generation: record.wal_generation,
        scope_hash: snapshot.reference.scope_hash,
        adapter_set_hash: snapshot.reference.adapter_set_hash,
        pools: snapshot.pools,
        accounts,
        transactions,
        native_transactions: proof.native_transactions.clone(),
    })
}

struct Replay<'a> {
    chain: &'a Chain,
    cfg: &'a YellowstoneConfig,
    segment: &'a Path,
    catalog: Option<(String, AdmittedCatalog)>,
    catalog_directory: PathBuf,
    legacy_catalog_path: PathBuf,
    directory: PathBuf,
    remaining: BTreeMap<String, BTreeMap<BankId, NativeManifestRef>>,
    limits: StreamLimits,
    current: Option<(SourceSession, u64)>,
    assembler: Option<StreamAssembler>,
    pending: BTreeMap<BankId, PendingBank>,
    banks: Vec<ReplayedBank>,
    unassembled_frames: u64,
    target_banks: &'a [(u64, &'a str)],
    selected_banks: BTreeMap<(u64, &'a str), SelectedBank>,
}

struct SelectedBank {
    catalog_identity: String,
    evidence: ArchivedBankEvidence,
    parent_state: BankAccountState,
    state: BankAccountState,
    scope_transition: Option<ScopeTransitionProof>,
}

struct SegmentAudit {
    summary: Value,
    genesis_hash: String,
    selected: Vec<SelectedBank>,
}

fn bank_report(mut summary: Value, genesis_hash: &str, selected: SelectedBank) -> Result<Value> {
    summary["catalog_identity"] = selected.catalog_identity.into();
    summary["bank_account_boundary"] = json!({
        "parent_state": selected.parent_state,
        "bank_state": selected.state,
    });
    summary["bank_evidence"] = json!({
        "archive_checksum": summary["checksum"],
        "catalog_identity": summary["catalog_identity"],
        "genesis_hash": genesis_hash,
        "selected": selected.evidence,
    });
    summary["bank_evidence_sha256"] = xone_domain::hash(&summary["bank_evidence"])?.into();
    Ok(summary)
}

fn check_bank_continuity(
    parent: &SelectedBank,
    child: &SelectedBank,
) -> Result<()> {
    let first = &parent.evidence;
    let second = &child.evidence;
    // Bank IDs are scoped to a source session. Across reconnects the verified
    // parent slot and block hash identify the predecessor.
    if second.parent_bank.slot != first.bank.slot
        || second.block.parent_hash != first.block.hash
        || second.block.timestamp_ms < first.block.timestamp_ms
        || second.scope_hash != first.scope_hash
        || second.adapter_set_hash != first.adapter_set_hash
        || parent.state != child.parent_state
        || first.block_height.zip(second.block_height)
            .is_some_and(|(first, second)| first.checked_add(1) != Some(second))
        || (second.session_id == first.session_id
            && (second.source_id != first.source_id
                || second.wal_generation != first.wal_generation
                || second.cursor.sequence < first.cursor.sequence
                || second.parent_bank != first.bank))
    {
        return Err(err("WAL_ARCHIVED_BANK_DISCONTINUITY"));
    }
    Ok(())
}

fn check_scope_handoff(previous: &SelectedBank, next: &SelectedBank) -> Result<()> {
    let first = &previous.evidence;
    let second = &next.evidence;
    let transition = next
        .scope_transition
        .as_ref()
        .ok_or_else(|| err("WAL_ARCHIVED_SCOPE_HANDOFF_REQUIRED"))?;
    let origin = transition
        .previous_evidence()
        .ok_or_else(|| err("WAL_ARCHIVED_SCOPE_HANDOFF_ORIGIN"))?;
    let predecessor = transition.previous();
    // The new segment already recomputed shared parent state from its sidecar.
    // Independently bind that sidecar to the old owner segment and pool scope.
    if predecessor.block != first.block
        || predecessor.scope_hash != first.scope_hash
        || predecessor.adapter_set_hash != first.adapter_set_hash
        || origin.manifest_sha256 != first.manifest_sha256
        || origin.catalog_identity != previous.catalog_identity
        || origin.source_id != first.source_id
        || origin.session_id != first.session_id
        || origin.wal_generation != first.wal_generation
        || origin.bank_id != first.bank.bank_id
        || origin.wal_cursor != first.cursor.sequence
        || origin.wal_record_sha256 != first.cursor.record_sha256
        || origin.bank_account_state.as_ref() != Some(&previous.state)
        || first.scope_hash == second.scope_hash
        || first.session_id == second.session_id
        || first.block.timestamp_ms > second.block.timestamp_ms
    {
        return Err(err("WAL_ARCHIVED_SCOPE_HANDOFF_ORIGIN"));
    }
    Ok(())
}

fn check_archive_deadline(cancelled: &impl Fn() -> bool) -> Result<()> {
    if cancelled() {
        return Err(err("WAL_ARCHIVED_BANK_DEADLINE"));
    }
    Ok(())
}

fn archived_chain(catalog: &AdmittedCatalog, boot: &Chain, pool_ids: &[String]) -> Result<Chain> {
    let ids: BTreeSet<_> = if pool_ids.is_empty() {
        boot.pools.iter().map(|pool| pool.id.as_str()).collect()
    } else {
        let ids: BTreeSet<_> = pool_ids.iter().map(String::as_str).collect();
        if ids.len() != pool_ids.len() {
            return Err(err("WAL_NATIVE_MANIFEST_SCOPE"));
        }
        ids
    };
    let mut chain = catalog.chain(boot);
    chain.pools.retain(|pool| ids.contains(pool.id.as_str()));
    if chain.pools.is_empty() || chain.pools.len() != ids.len() {
        return Err(err("WAL_NATIVE_MANIFEST_SCOPE"));
    }
    Ok(chain)
}

impl Replay<'_> {
    fn admit(&mut self, record: CapturedFrame, cancelled: &impl Fn() -> bool) -> Result<()> {
        let source = &record.frame.source;
        if !self.current.as_ref().is_some_and(|(active, generation)| {
            active == source && *generation == record.wal_generation
        }) {
            if !self.pending.is_empty() {
                return Err(err("WAL_NATIVE_UNCOMMITTED_BANK"));
            }
            self.current = Some((source.clone(), record.wal_generation));
            self.assembler = None;
            self.catalog = None;
        }
        let Some(refs) = self
            .remaining
            .get(&source.session_id)
            .filter(|refs| !refs.is_empty())
        else {
            // The WAL hash chain still covers frames from abandoned connections.
            self.unassembled_frames += 1;
            return Ok(());
        };
        let event = project_yellowstone(&record, self.limits)?;
        if let Some(bank) = event.bank() {
            if !self.pending.contains_key(bank) {
                if let Some(reference) = refs.get(bank) {
                    let reference = reference.clone();
                    // The archive inventories committed Banks. The start of
                    // their parent chain may have arrived after this frame.
                    if let Some((first, first_reference)) = refs
                        .first_key_value()
                        .filter(|(first, _)| self.assembler.is_none() && *first != bank)
                    {
                        let first = first.clone();
                        self.load_bank(&record, &first, first_reference.clone(), cancelled)?;
                    }
                    self.load_bank(&record, bank, reference, cancelled)?;
                } else if self.assembler.is_some() {
                    return Err(err("WAL_NATIVE_MANIFEST_REQUIRED"));
                }
            }
        }
        let Some(assembler) = self.assembler.as_mut() else {
            self.unassembled_frames += 1;
            return Ok(());
        };
        let (catalog_identity, catalog) = self
            .catalog
            .as_ref()
            .ok_or_else(|| err("WAL_NATIVE_CATALOG_REQUIRED"))?;
        assembler.admit(
            ProjectedEvent {
                source: source.clone(),
                sequence: record.frame.sequence,
                event,
            },
            Admission::Replay,
        )?;
        if self
            .pending
            .values()
            .try_fold(assembler.usage().bytes, |bytes, bank| {
                bytes.checked_add(bank.retained_bytes)
            })
            .is_none_or(|bytes| bytes > self.limits.max_bytes)
        {
            return Err(err("STREAM_COMBINED_BUFFER_LIMIT"));
        }
        while let Some(bank) = assembler.commit_next()? {
            let proof = self
                .pending
                .remove(&bank.bank)
                .ok_or_else(|| err("WAL_NATIVE_MANIFEST_REQUIRED"))?;
            if bank.blockhash != proof.blockhash {
                return Err(err("WAL_NATIVE_BLOCKHASH"));
            }
            if let Some(pin) =
                self.target_banks.iter().copied().find(|(slot, hash)| {
                    *slot == bank.bank.slot && *hash == bank.blockhash.as_str()
                })
            {
                if self.selected_banks.contains_key(&pin) {
                    return Err(err("WAL_ARCHIVED_BANK_AMBIGUOUS"));
                }
                let chain = archived_chain(catalog, self.chain, &proof.pool_ids)?;
                // A published Bank can follow replayed intermediate Banks in
                // the same session. The assembler proved all intervening links.
                let scope_transition = proof.scope_transition.as_ref().or_else(|| {
                    self.banks.iter().rev().take_while(|previous| {
                        previous.session_id == source.session_id
                            && previous.wal_generation == record.wal_generation
                    }).find_map(|previous| previous.scope_transition.as_ref())
                }).cloned();
                self.selected_banks.insert(
                    pin,
                    SelectedBank {
                        catalog_identity: catalog_identity.clone(),
                        state: bank_account_state(&bank.accounts, || check_archive_deadline(cancelled))?,
                        evidence: materialize_bank(
                            &chain,
                            &bank,
                            &proof,
                            &record,
                            self.limits,
                            cancelled,
                        )?,
                        parent_state: proof.parent_state.ok_or_else(|| err("WAL_NATIVE_MANIFEST_REQUIRED"))?,
                        scope_transition,
                    },
                );
            }
            self.remaining
                .get_mut(&source.session_id)
                .and_then(|refs| refs.remove(&bank.bank))
                .ok_or_else(|| err("WAL_NATIVE_MANIFEST_REQUIRED"))?;
            self.banks.push(ReplayedBank {
                bank: bank.bank,
                blockhash: bank.blockhash,
                parent_bank: bank.parent.bank,
                parent_blockhash: bank.parent.blockhash,
                source_id: source.source_id.clone(),
                session_id: source.session_id.clone(),
                wal_generation: record.wal_generation,
                cursor: record.cursor.clone(),
                manifest_version: proof.version,
                manifest_sha256: proof.sha256,
                catalog_identity: catalog_identity.clone(),
                account_count: bank.accounts.len(),
                account_version_count: bank.account_versions.len(),
                transaction_count: bank.transactions.len(),
                native_transactions: proof.native_transactions,
                scope_transition: proof.scope_transition,
            });
        }
        Ok(())
    }

    fn load_bank(
        &mut self,
        record: &CapturedFrame,
        bank: &BankId,
        reference: NativeManifestRef,
        cancelled: &impl Fn() -> bool,
    ) -> Result<()> {
        if self.pending.len() >= self.limits.max_slots {
            return Err(err("BANK_MANIFEST_WINDOW_LIMIT"));
        }
        let source = &record.frame.source;
        let load_pool_ids = if reference.load_pool_ids.is_empty() {
            &reference.pool_ids
        } else {
            &reference.load_pool_ids
        };
        if self.catalog.is_none() {
            let path = if reference.catalog_identity.is_empty() {
                self.legacy_catalog_path.clone()
            } else if xone_domain::native_valuation::canonical_hex(&reference.catalog_identity, 32) {
                self.catalog_directory.join(format!("{}.json", reference.catalog_identity))
            } else {
                return Err(err("WAL_NATIVE_CATALOG_DIGEST"));
            };
            let catalog = AdmittedCatalog::load(&path, self.chain, self.cfg)?;
            self.catalog = Some((catalog.identity()?, catalog));
        }
        let (identity, catalog) = self
            .catalog
            .as_ref()
            .ok_or_else(|| err("WAL_NATIVE_CATALOG_REQUIRED"))?;
        if !reference.catalog_identity.is_empty() && &reference.catalog_identity != identity {
            return Err(err("WAL_NATIVE_CATALOG_DIGEST"));
        }
        let chain = archived_chain(catalog, self.chain, load_pool_ids)?;
        let proof = BankManifest::load(
            &self.directory.join(&reference.filename),
            self.cfg,
            &chain,
            catalog,
            source,
            bank,
        )?;
        if xone_domain::hash(&proof.manifest)? != reference.sha256
            || proof.manifest.bank.blockhash != reference.blockhash
        {
            return Err(err("WAL_NATIVE_MANIFEST_DIGEST"));
        }
        if let Some(transition) = &reference.scope_transition {
            if self.assembler.is_some()
                || !transition.matches_first_manifest(
                    &reference.filename, &reference.blockhash, &reference.sha256,
                )
            {
                return Err(err("WAL_SCOPE_TRANSITION_ANCHOR"));
            }
            let origin = transition.previous_native.as_ref()
                .ok_or_else(|| err("WAL_SCOPE_TRANSITION_ORIGIN"))?;
            // If the preceding session is in this segment, its audited WAL
            // receipt must match the older owner boundary pinned by the proof.
            if self.banks.iter().any(|bank| bank.session_id == origin.session_id)
                && !self.banks.iter().any(|bank| {
                    bank.session_id == origin.session_id
                        && bank.source_id == origin.source_id
                        && bank.wal_generation == origin.wal_generation
                        && bank.cursor.sequence == origin.wal_cursor
                        && bank.cursor.record_sha256 == origin.wal_record_sha256
                        && bank.bank.bank_id == origin.bank_id
                        && bank.bank.slot == transition.previous().block.number_or_slot
                        && bank.blockhash == transition.previous().block.hash
                        && bank.manifest_sha256 == transition.previous_manifest_sha256()
                        && bank.catalog_identity == origin.catalog_identity
                })
            {
                return Err(err("WAL_SCOPE_TRANSITION_ORIGIN"));
            }
            check_archive_deadline(cancelled)?;
            let (old_raw, old_catalog) = wal_segments::read_scope_parent(
                self.segment, transition, self.cfg.max_manifest_bytes as u64,
            )?;
            transition.reverify(
                self.chain, &old_catalog, &old_raw, &proof, self.limits.max_updates,
                || check_archive_deadline(cancelled),
            )?;
        }
        let parent_state = self.target_banks.iter().any(|(slot, hash)| {
            *slot == bank.slot && *hash == reference.blockhash
        }).then(|| {
            bank_account_state(&proof.parent.accounts, || check_archive_deadline(cancelled))
        }).transpose()?;
        if self.assembler.is_none() {
            let mut assembler = StreamAssembler::new(self.limits)?;
            assembler.anchor_accounts(
                proof.parent,
                proof.parent_proof,
                record.frame.sequence,
                proof.scope,
                record.wal_generation,
            )?;
            self.assembler = Some(assembler);
        }
        let assembler = self
            .assembler
            .as_mut()
            .ok_or_else(|| err("STREAM_ANCHOR"))?;
        if !proof.manifest.skipped_slots.is_empty() {
            assembler.prove_skipped(SkippedRangeProof {
                source: source.clone(),
                parent: proof.manifest.parent.anchor(),
                target: proof.manifest.bank.anchor(),
                skipped_slots: proof.manifest.skipped_slots,
            })?;
        }
        assembler.seal_native_versions(source, proof.native_writes)?;
        assembler.seal_accounts(source, proof.completion)?;
        self.pending.insert(
            bank.clone(),
            PendingBank {
                blockhash: reference.blockhash,
                sha256: reference.sha256,
                version: proof.manifest.version,
                retained_bytes: proof.retained_bytes,
                timestamp_ms: proof.manifest.timestamp_ms,
                pool_ids: reference.pool_ids,
                parent_state,
                native_transactions: proof.manifest.native_transactions,
                scope_transition: reference.scope_transition,
            },
        );
        Ok(())
    }
}

/// Verify a closed archive against a manifest checksum obtained from a trusted
/// inventory. Use the configuration and admitted catalog for its captured scope.
pub fn verify_archived_segment(
    config: &ConfigSnapshot,
    chain_key: &str,
    segment: &Path,
    expected_checksum: &str,
) -> Result<Value> {
    if wal_segments::is_frame_only(segment)? {
        let cfg = config
            .config
            .yellowstone
            .get(chain_key)
            .ok_or_else(|| err("YELLOWSTONE_CONFIG_REQUIRED"))?;
        let limits = FrameWalLimits {
            max_frame_bytes: cfg.max_frame_bytes,
            max_total_bytes: cfg.max_wal_bytes,
            max_records: cfg.max_wal_records,
        };
        let max_bytes = cfg
            .archive_retention
            .as_ref()
            .map_or(cfg.max_wal_bytes as u64, |retention| retention.max_bytes);
        let frames = wal_segments::verify_frame_only_archive(
            segment,
            chain_key,
            limits,
            max_bytes,
            expected_checksum,
        )?;
        return Ok(json!({
            "scope": "offline-frame-only-wal-segment",
            "evidence_only": true,
            "chain": chain_key,
            "checksum": frames.checksum,
            "verified_frames": frames.last_cursor.sequence,
            "last_cursor": frames.last_cursor,
            "last_frame_generation": frames.last_frame_generation,
            "wal_bytes": frames.wal_bytes,
            "sessions": frames.sessions,
        }));
    }
    let audit = replay_archived_segment(config, chain_key, segment, expected_checksum, &[], &|| false)?;
    Ok(audit.summary)
}

/// Recover one explicitly pinned historical Bank only after the entire owner
/// segment has passed offline verification. The result is evidence, not a
/// checkpoint or publishable online generation.
pub fn verify_archived_bank(
    config: &ConfigSnapshot,
    chain_key: &str,
    segment: &Path,
    expected_checksum: &str,
    slot: u64,
    blockhash: &str,
) -> Result<Value> {
    xone_domain::raydium::validate_pubkey(blockhash).map_err(|_| err("WAL_ARCHIVED_BANK_PIN"))?;
    let mut audit = replay_archived_segment(
        config,
        chain_key,
        segment,
        expected_checksum,
        &[(slot, blockhash)],
        &|| false,
    )?;
    let selected = audit
        .selected
        .pop()
        .ok_or_else(|| err("WAL_ARCHIVED_BANK_NOT_FOUND"))?;
    bank_report(audit.summary, &audit.genesis_hash, selected)
}

pub(crate) struct RetainedBankPin {
    pub(crate) segment: String,
    pub(crate) checksum: String,
    pub(crate) slot: u64,
    pub(crate) blockhash: String,
}

impl RetainedBankPin {
    fn valid_segment(&self) -> bool {
        !self.segment.is_empty()
            && self.segment.len() <= 256
            && self.segment.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
    }
}

/// A pair can span sealed segments. Each segment is verified once, then the
/// selected Banks are checked before returning either evidence report.
pub(crate) fn retained_bank_reports(
    config: &ConfigSnapshot,
    chain: &str,
    pins: &[RetainedBankPin],
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>> {
    if !matches!(pins, [_] | [_, _]) || pins.iter().any(|pin| !pin.valid_segment()) {
        return Err(err("WAL_ARCHIVED_BANK_PIN"));
    }
    let root = wal_segments::configured_wal_path(config, chain).with_extension("archives");
    let paths: Vec<_> = pins.iter().map(|pin| root.join(&pin.segment)).collect();
    let archives: Vec<_> = pins
        .iter()
        .zip(&paths)
        .map(|(pin, segment)| ArchivedBankPin {
            segment,
            checksum: &pin.checksum,
            slot: pin.slot,
            blockhash: &pin.blockhash,
        })
        .collect();
    archived_bank_reports(config, chain, &archives, PairContinuity::SameScope, cancelled)
}

/// Exact archived segment and Bank to verify, independent of the live WAL path.
pub struct ArchivedBankPin<'a> {
    pub segment: &'a Path,
    pub checksum: &'a str,
    pub slot: u64,
    pub blockhash: &'a str,
}

impl<'a> ArchivedBankPin<'a> {
    fn target(&self) -> (u64, &'a str) {
        (self.slot, self.blockhash)
    }
}

/// Return the same bounded JSON pair as the authenticated owner endpoint after
/// independently reconstructing both Banks and comparing complete parent state.
pub fn verify_archived_bank_pair(
    config: &ConfigSnapshot,
    chain: &str,
    pins: &[ArchivedBankPin<'_>; 2],
) -> Result<Vec<u8>> {
    archived_bank_reports(config, chain, pins, PairContinuity::SameScope, &|| false)
}

/// Compare the old Bank with the independently reconstructed parent-side
/// evidence of the selected Bank's new scope.
pub fn verify_archived_scope_handoff(
    config: &ConfigSnapshot,
    chain: &str,
    pins: &[ArchivedBankPin<'_>; 2],
) -> Result<Vec<u8>> {
    archived_bank_reports(config, chain, pins, PairContinuity::ScopeHandoff, &|| false)
}

enum PairContinuity {
    SameScope,
    ScopeHandoff,
}

fn archived_bank_reports(
    config: &ConfigSnapshot,
    chain: &str,
    pins: &[ArchivedBankPin<'_>],
    continuity: PairContinuity,
    cancelled: &impl Fn() -> bool,
) -> Result<Vec<u8>> {
    if pins.windows(2).any(|pair| pair[0].slot >= pair[1].slot)
        || pins.iter().any(|pin| {
            !xone_domain::native_valuation::canonical_hex(pin.checksum, 32)
                || xone_domain::raydium::validate_pubkey(pin.blockhash).is_err()
        })
    {
        return Err(err("WAL_ARCHIVED_BANK_PIN"));
    }
    let read = |pin: &ArchivedBankPin<'_>, targets: &[(u64, &str)]| {
        match std::fs::symlink_metadata(pin.segment) {
            Ok(metadata) if metadata.file_type().is_dir() => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(err("WAL_ARCHIVED_SEGMENT_NOT_FOUND"));
            }
            _ => return Err(err("WAL_SEGMENT_LAYOUT")),
        }
        replay_archived_segment(config, chain, pin.segment, pin.checksum, targets, cancelled)
    };
    let audits = match pins {
        [first, second] if first.segment == second.segment => {
            if first.checksum != second.checksum {
                return Err(err("WAL_SEGMENT_EXPECTED_CHECKSUM"));
            }
            vec![read(first, &[first.target(), second.target()])?]
        }
        [first, second] => vec![read(first, &[first.target()])?, read(second, &[second.target()])?],
        [first] => vec![read(first, &[first.target()])?],
        _ => return Err(err("WAL_ARCHIVED_BANK_PIN")),
    };
    let mut banks = audits.into_iter().flat_map(|audit| {
        audit.selected.into_iter().map(move |bank| (audit.summary.clone(), audit.genesis_hash.clone(), bank))
    });
    let (summary, genesis, first) = banks.next().ok_or_else(|| err("WAL_ARCHIVED_BANK_NOT_FOUND"))?;
    let mut bytes = Vec::new();
    if pins.len() == 2 {
        let (next_summary, next_genesis, second) = banks.next().ok_or_else(|| err("WAL_ARCHIVED_BANK_NOT_FOUND"))?;
        if genesis != next_genesis
            || (pins[0].segment != pins[1].segment
                && first.evidence.session_id == second.evidence.session_id)
        {
            return Err(err("WAL_ARCHIVED_BANK_DISCONTINUITY"));
        }
        match continuity {
            PairContinuity::SameScope => check_bank_continuity(&first, &second)?,
            PairContinuity::ScopeHandoff => check_scope_handoff(&first, &second)?,
        }
        bytes.push(b'[');
        write_bank_report(&mut bytes, bank_report(summary, &genesis, first)?, cancelled)?;
        bytes.push(b',');
        write_bank_report(&mut bytes, bank_report(next_summary, &next_genesis, second)?, cancelled)?;
        bytes.push(b']');
        return Ok(bytes);
    }
    write_bank_report(&mut bytes, bank_report(summary, &genesis, first)?, cancelled)?;
    Ok(bytes)
}

fn write_bank_report(
    bytes: &mut Vec<u8>,
    report: Value,
    cancelled: &impl Fn() -> bool,
) -> Result<()> {
    let start = bytes.len();
    let mut output = BoundedReport {
        bytes,
        start,
        cancelled,
    };
    serde_json::to_writer(&mut output, &report).map_err(|_| {
        if cancelled() {
            err("WAL_ARCHIVED_BANK_DEADLINE")
        } else {
            err("WAL_ARCHIVED_BANK_REPORT_LIMIT")
        }
    })
}

struct BoundedReport<'a, F> {
    bytes: &'a mut Vec<u8>,
    start: usize,
    cancelled: &'a F,
}

impl<F: Fn() -> bool> Write for BoundedReport<'_, F> {
    fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
        if (self.cancelled)()
            || chunk.len() > (32usize << 20).saturating_sub(self.bytes.len() - self.start)
        {
            return Err(std::io::ErrorKind::Other.into());
        }
        self.bytes.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn replay_archived_segment(
    config: &ConfigSnapshot,
    chain_key: &str,
    segment: &Path,
    expected_checksum: &str,
    target_banks: &[(u64, &str)],
    cancelled: &impl Fn() -> bool,
) -> Result<SegmentAudit> {
    if cancelled() {
        return Err(err("WAL_ARCHIVED_BANK_DEADLINE"));
    }
    if wal_segments::is_frame_only(segment)? {
        return Err(err("WAL_ARCHIVED_BANK_NOT_FOUND"));
    }
    let chain = config
        .config
        .chains
        .iter()
        .find(|chain| chain.key == chain_key)
        .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
    let cfg = config
        .config
        .yellowstone
        .get(chain_key)
        .ok_or_else(|| err("YELLOWSTONE_CONFIG_REQUIRED"))?;
    let max_bytes = cfg
        .archive_retention
        .as_ref()
        .map_or(cfg.max_wal_bytes as u64, |retention| retention.max_bytes);
    if !std::fs::symlink_metadata(segment).is_ok_and(|metadata| metadata.file_type().is_dir()) {
        return Err(err("WAL_SEGMENT_LAYOUT"));
    }
    let stored_bytes = wal_segments::size(segment)?;
    let manifest = wal_segments::read_manifest(segment, max_bytes)?;
    if manifest.checksum != expected_checksum {
        return Err(err("WAL_SEGMENT_EXPECTED_CHECKSUM"));
    }
    if stored_bytes > max_bytes || manifest.bytes == 0 || manifest.bytes > max_bytes {
        return Err(err("WAL_SEGMENT_BYTE_LIMIT"));
    }
    let commit: ArchivedCommit =
        serde_json::from_value(manifest.commit).map_err(|_| err("WAL_SEGMENT_OWNER_BINDING"))?;
    let wal = FrameWal::open_sealed_with_cancel(
        segment,
        chain_key,
        FrameWalLimits {
            max_frame_bytes: cfg.max_frame_bytes,
            max_total_bytes: cfg.max_wal_bytes,
            max_records: cfg.max_wal_records,
        },
        cancelled,
    ).map_err(|error| {
        if error.0 == "STREAM_WAL_VERIFY_CANCELLED" {
            err("WAL_ARCHIVED_BANK_DEADLINE")
        } else {
            error
        }
    })?;
    let uncommitted_end = if wal.len() > commit.cursor.sequence {
        Some(wal.read(wal.len())?.cursor)
    } else {
        None
    };
    if wal.len() < commit.cursor.sequence
        || wal.recovery_cursor() != commit.cursor
        || manifest.uncommitted_end != uncommitted_end
    {
        return Err(err("WAL_SEGMENT_UNCOMMITTED_TAIL"));
    }
    let boundary = wal.read(commit.cursor.sequence)?;
    if commit.chain != chain.key
        || commit.source_id != boundary.frame.source.source_id
        || commit.session_id != boundary.frame.source.session_id
        || commit.wal_generation != boundary.wal_generation
        || commit.cursor != boundary.cursor
        || commit.commit_id.is_empty()
    {
        return Err(err("WAL_SEGMENT_OWNER_BINDING"));
    }
    let directory = segment.join("NATIVE_MANIFESTS");
    wal_segments::check_scope_parent_inventory(segment, &manifest.native_refs)?;
    let mut replay = Replay {
        chain,
        cfg,
        segment,
        catalog: None,
        catalog_directory: segment.join("NATIVE_CATALOGS"),
        legacy_catalog_path: config.resolve(&cfg.catalog_file),
        remaining: native_inventory(&directory, manifest.native_refs)?,
        directory,
        limits: StreamLimits {
            max_bytes: cfg.max_stream_bytes,
            max_slots: cfg.max_stream_slots,
            max_updates: cfg.max_stream_updates,
        },
        current: None,
        assembler: None,
        pending: BTreeMap::new(),
        banks: Vec::new(),
        unassembled_frames: 0,
        target_banks,
        selected_banks: BTreeMap::new(),
    };
    // The pinned archive and native manifest bind the captured providers.
    // Live source admission can change after these sessions were sealed.
    let mut sessions = ArchiveSessions::default();
    wal.replay_from(&WalCursor::start(), |record| {
        if cancelled() {
            return Err(err("WAL_ARCHIVED_BANK_DEADLINE"));
        }
        sessions.observe(&record)?;
        if record.cursor.sequence > commit.cursor.sequence {
            replay.unassembled_frames += 1;
            return Ok(());
        }
        replay.admit(record, cancelled)
    })?;
    if !sessions.matches(&manifest.sessions) {
        return Err(err("WAL_SEGMENT_SESSION_INVENTORY"));
    }
    if replay.remaining.values().any(|refs| !refs.is_empty()) || !replay.pending.is_empty() {
        return Err(err("WAL_NATIVE_UNCOMMITTED_BANK"));
    }
    let last = replay
        .banks
        .last()
        .ok_or_else(|| err("WAL_NATIVE_UNCOMMITTED_BANK"))?;
    if last.bank != commit.bank
        || last.blockhash != commit.blockhash
        || last.cursor != commit.cursor
        || last.source_id != commit.source_id
        || last.session_id != commit.session_id
        || last.wal_generation != commit.wal_generation
    {
        return Err(err("WAL_SEGMENT_TERMINAL_BANK"));
    }
    if commit.finalized_witness.as_ref().is_some_and(|witness| {
        !witness.matches_bank(
            last.bank.slot,
            &last.blockhash,
            last.parent_bank.slot,
            &last.parent_blockhash,
        )
    }) {
        return Err(err("WAL_SEGMENT_FINALIZED_WITNESS_CONFLICT"));
    }
    let mut summary = json!({
        "scope":"offline-native-wal-segment",
        "evidence_only":true,
        "chain":chain_key,
        "checksum":manifest.checksum,
        "commit_id":commit.commit_id,
        "catalog_identity":last.catalog_identity,
        "verified_frames":wal.len(),
        "uncommitted_tail_frames":wal.len() - commit.cursor.sequence,
        "frames_outside_assembled_ranges":replay.unassembled_frames,
        "banks":replay.banks,
    });
    if let Some(witness) = commit.finalized_witness {
        summary["finalized_witness"] = serde_json::to_value(witness)
            .map_err(|_| err("WAL_SEGMENT_FINALIZED_WITNESS_ENCODING"))?;
    }
    let selected = target_banks
        .iter()
        .map(|pin| {
            replay
                .selected_banks
                .remove(pin)
                .ok_or_else(|| err("WAL_ARCHIVED_BANK_NOT_FOUND"))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(SegmentAudit {
        summary,
        genesis_hash: chain.genesis_hash.clone(),
        selected,
    })
}
