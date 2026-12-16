//! Proof of a shared canonical parent when the native account scope changes.
use super::StreamEvidence;
use crate::{
    bank_manifest::{key, AdmittedCatalog, BankManifest, VerifiedManifest},
    committed_stream_source::valid_digest,
    stream::{
        account_fingerprint, bank_account_state, AccountUpdate, BankAccountState, BankAnchor,
        BankId, CommittedBank, ExpectedAccountVersion, Pubkey,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};
use xone_config::Chain;
use xone_domain::{err, hash, Result, SnapshotRef};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScopeTransitionOrigin {
    pub(crate) source_id: String,
    pub(crate) session_id: String,
    pub(crate) bank_id: u64,
    pub(crate) wal_generation: u64,
    pub(crate) wal_cursor: u64,
    pub(crate) wal_record_sha256: String,
    pub(crate) catalog_identity: String,
    pub(crate) catalog_revision: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) manifest_pool_ids: Vec<String>,
}

impl From<&StreamEvidence> for ScopeTransitionOrigin {
    fn from(evidence: &StreamEvidence) -> Self {
        Self {
            source_id: evidence.source_id.clone(),
            session_id: evidence.session_id.clone(),
            bank_id: evidence.bank_id,
            wal_generation: evidence.wal_generation,
            wal_cursor: evidence.wal_cursor,
            wal_record_sha256: evidence.wal_record_sha256.clone(),
            catalog_identity: evidence.catalog_identity.clone(),
            catalog_revision: evidence.catalog_revision,
            manifest_pool_ids: evidence.manifest_pool_ids.clone(),
        }
    }
}

/// Compact owner evidence. Recheck it by reconstructing the old committed Bank,
/// loading the new native manifest, and recomputing this certificate.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ScopeTransitionProof {
    version: u32,
    previous: SnapshotRef,
    previous_manifest_sha256: String,
    previous_accounts: BankAccountState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) previous_native: Option<ScopeTransitionOrigin>,
    source_id: String,
    session_id: String,
    first_bank: BankId,
    first_bank_blockhash: String,
    first_manifest_sha256: String,
    parent_accounts: BankAccountState,
    shared_accounts: BankAccountState,
    shared_count: usize,
}

impl ScopeTransitionProof {
    pub(crate) fn previous(&self) -> &SnapshotRef {
        &self.previous
    }

    pub(crate) fn previous_manifest_sha256(&self) -> &str {
        &self.previous_manifest_sha256
    }

    pub(crate) fn previous_accounts(&self) -> &BankAccountState {
        &self.previous_accounts
    }

    // The first Bank may precede the first *published* Bank in the new
    // session. Only bind IDs and manifest hashes when the slots coincide.
    pub(crate) fn matches_publication(
        &self,
        source_id: &str,
        session_id: &str,
        bank_id: u64,
        manifest_sha256: &str,
        accounts: Option<&BankAccountState>,
        witness: &crate::rpc::FinalizedBankWitness,
    ) -> bool {
        let previous = &self.previous.block;
        if self.version != 1
            || self.shared_count == 0
            || !valid_digest(&self.first_manifest_sha256)
            || ![&self.previous_accounts, &self.parent_accounts, &self.shared_accounts]
                .iter()
                .all(|state| valid_digest(&state.scope_sha256) && valid_digest(&state.state_sha256))
            // All Banks in the session inherit the assembler's account keys,
            // even when the first published Bank follows intermediate Banks.
            || accounts.is_some_and(|state| state.scope_sha256 != self.parent_accounts.scope_sha256)
            || self.source_id != source_id
            || self.session_id != session_id
            || self.first_bank.slot <= previous.number_or_slot
            || self.first_bank.slot > witness.slot
            || self.first_bank_blockhash.len() > 44
            || xone_domain::raydium::validate_pubkey(&self.first_bank_blockhash).is_err()
            || self.first_bank_blockhash == previous.hash
            || self.first_bank_blockhash == previous.parent_hash
        {
            return false;
        }
        if self.first_bank.slot == witness.slot {
            return self.first_bank.bank_id == bank_id
                && self.first_bank_blockhash == witness.blockhash
                && self.first_manifest_sha256 == manifest_sha256
                && witness.parent_slot == previous.number_or_slot
                && witness.previous_blockhash == previous.hash;
        }
        // A later publication can witness the first Bank as its parent only
        // when both slot and hash match. Otherwise all three Banks differ.
        witness.parent_slot >= self.first_bank.slot
            && self.first_bank_blockhash != witness.blockhash
            && ((witness.parent_slot == self.first_bank.slot)
                == (witness.previous_blockhash == self.first_bank_blockhash))
    }

    pub(crate) fn previous_evidence(&self) -> Option<StreamEvidence> {
        let previous = self.previous_native.as_ref()?;
        Some(StreamEvidence {
            version: 1,
            kind: "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK".into(),
            source_id: previous.source_id.clone(),
            session_id: previous.session_id.clone(),
            proto_commit: crate::stream::PROJECTION_SCHEMA_COMMIT.into(),
            bank_id: previous.bank_id,
            wal_generation: previous.wal_generation,
            wal_cursor: previous.wal_cursor,
            wal_record_sha256: previous.wal_record_sha256.clone(),
            manifest_sha256: self.previous_manifest_sha256.clone(),
            manifest_bytes: 0,
            manifest_pool_ids: previous.manifest_pool_ids.clone(),
            intermediate_manifests: Vec::new(),
            bank_account_state: Some(self.previous_accounts.clone()),
            finalized_witness: None,
            catalog_revision: previous.catalog_revision,
            catalog_identity: previous.catalog_identity.clone(),
            operator_catalog_identity: None,
            scope_transition: None,
        })
    }

    pub(crate) fn matches_first_manifest(
        &self,
        filename: &str,
        blockhash: &str,
        sha: &str,
    ) -> bool {
        self.first_bank_blockhash == blockhash
            && self.first_manifest_sha256 == sha
            && crate::wal_segments::manifest_filename_key(filename).is_some_and(
                |(session, bank)| self.session_id == session && self.first_bank == bank,
            )
    }

    pub(crate) fn reverify(
        &self,
        chain: &Chain,
        catalog: &AdmittedCatalog,
        old_raw: &BankManifest,
        new_verified: &VerifiedManifest,
        max_accounts: usize,
        check: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let evidence = self
            .previous_evidence()
            .ok_or_else(|| err("STREAM_SCOPE_TRANSITION_ORIGIN_MISSING"))?;
        let scope = previous_scope(chain, catalog, &evidence, old_raw)?;
        let old_bank = reconstruct_committed_scope(
            &self.previous,
            &evidence,
            old_raw,
            scope.as_ref(),
            max_accounts,
            &check,
        )?;
        let reconstructed = verify_parent_transition(
            &self.previous,
            &evidence,
            &old_bank,
            old_raw,
            new_verified,
            max_accounts,
            check,
        )?;
        if reconstructed != *self {
            return Err(err("STREAM_SCOPE_TRANSITION_PROOF_CONFLICT"));
        }
        Ok(())
    }
}

pub(crate) fn verify_parent_transition(
    previous: &SnapshotRef,
    previous_evidence: &StreamEvidence,
    old_bank: &CommittedBank,
    old_manifest: &BankManifest,
    target: &VerifiedManifest,
    max_accounts: usize,
    check: impl Fn() -> Result<()>,
) -> Result<ScopeTransitionProof> {
    check_manifest_identity(
        previous,
        previous_evidence,
        old_manifest,
        max_accounts,
        &check,
    )?;
    let previous_accounts = committed_state(
        previous_evidence,
        old_bank,
        old_manifest,
        max_accounts,
        &check,
    )?;
    let manifest = &target.manifest;
    let parent = &target.parent;
    if !matches!(manifest.version, 2..=5)
        || manifest.chain_key != previous.block.chain_key
        || manifest.genesis_hash != old_manifest.genesis_hash
        || manifest.source_id != parent.source.source_id
        || manifest.session_id != parent.source.session_id
        || manifest.parent.anchor() != parent.anchor
        || parent.anchor.bank.slot != previous.block.number_or_slot
        || parent.anchor.blockhash != previous.block.hash
        || manifest.bank.slot <= parent.anchor.bank.slot
        || parent.source != target.parent_proof.source
        || parent.anchor != target.parent_proof.anchor
    {
        return Err(err("STREAM_SCOPE_TRANSITION_PARENT_UNPROVEN"));
    }
    let same_session = manifest.source_id == old_manifest.source_id
        && manifest.session_id == old_manifest.session_id;
    if same_session && parent.anchor.bank != old_bank.bank {
        return Err(err("STREAM_SCOPE_TRANSITION_PARENT_UNPROVEN"));
    }
    if parent.accounts.is_empty()
        || target.scope.len() > max_accounts
        || manifest.parent_accounts.len() > max_accounts
        || !parent.accounts.keys().eq(target.scope.iter())
        || !target
            .parent_proof
            .final_versions
            .keys()
            .eq(target.scope.iter())
    {
        return Err(err("STREAM_SCOPE_TRANSITION_ACCOUNT_SCOPE"));
    }

    // Bind each parent version back to its exact row in the native manifest.
    // VerifiedManifest can project a subset when the native source retained a
    // wider scope, so verify the entire requested subset but no unrelated keys.
    let mut matched = BTreeSet::new();
    for row in &manifest.parent_accounts {
        check()?;
        let id = key(&row.pubkey)?;
        let Some(account) = parent.accounts.get(&id) else {
            continue;
        };
        let expected = &target.parent_proof.final_versions[&id];
        if !matched.insert(id)
            || !valid_version(&id, account, &parent.anchor)
            || ExpectedAccountVersion::of(account) != *expected
            || ExpectedAccountVersion::of(&row.account()?) != *expected
        {
            return Err(err("STREAM_SCOPE_TRANSITION_PARENT_VERSION"));
        }
    }
    if matched.len() != parent.accounts.len() {
        return Err(err("STREAM_SCOPE_TRANSITION_PARENT_VERSION"));
    }

    let mut shared = BTreeMap::new();
    for (id, before) in &old_bank.accounts {
        check()?;
        let Some(after) = parent.accounts.get(id) else {
            continue;
        };
        // A reconnect can assign a different Bank ID and normalize a parent row
        // to version zero. Compare source-local version identities only within
        // one session. Both sides already proved their own versions above.
        if !same_contents(before, after)
            || same_session && account_fingerprint(before) != account_fingerprint(after)
        {
            return Err(err("STREAM_SCOPE_TRANSITION_SHARED_ACCOUNT_CONFLICT"));
        }
        shared.insert(*id, before.clone());
    }
    if shared.is_empty() {
        return Err(err("STREAM_SCOPE_TRANSITION_NO_SHARED_ACCOUNTS"));
    }
    let parent_accounts = bank_account_state(&parent.accounts, &check)?;
    check()?;
    Ok(ScopeTransitionProof {
        version: 1,
        previous: previous.clone(),
        previous_manifest_sha256: previous_evidence.manifest_sha256.clone(),
        previous_accounts,
        previous_native: Some(previous_evidence.into()),
        source_id: manifest.source_id.clone(),
        session_id: manifest.session_id.clone(),
        first_bank: manifest.bank.anchor().bank,
        first_bank_blockhash: manifest.bank.blockhash.clone(),
        first_manifest_sha256: hash(manifest)?,
        parent_accounts,
        shared_accounts: bank_account_state(&shared, &check)?,
        shared_count: shared.len(),
    })
}

fn check_catalog(
    chain: &Chain,
    catalog: &AdmittedCatalog,
    evidence: &StreamEvidence,
    manifest: &BankManifest,
) -> Result<()> {
    if catalog.version != 1
        || catalog.revision == 0
        || catalog.revision != evidence.catalog_revision
        || chain.key != catalog.chain_key
        || chain.genesis_hash != catalog.genesis_hash
        || catalog.chain_key != manifest.chain_key
        || catalog.genesis_hash != manifest.genesis_hash
        || catalog.identity()? != evidence.catalog_identity
        || manifest.catalog_identity != evidence.catalog_identity
    {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_BINDING"));
    }
    Ok(())
}

/// Resolve the exact owner account keys against the old effective catalog. The
/// committed manifest pool IDs may include dependencies for unpublished pools.
pub(crate) fn committed_scope_projection(
    chain: &Chain,
    catalog: &AdmittedCatalog,
    evidence: &StreamEvidence,
    manifest: &BankManifest,
) -> Result<BTreeSet<Pubkey>> {
    check_catalog(chain, catalog, evidence, manifest)?;
    let pool_ids: BTreeSet<_> = evidence.manifest_pool_ids.iter().collect();
    let mut old = catalog.chain(chain);
    old.pools.retain(|pool| pool_ids.contains(&pool.id));
    let found: BTreeSet<_> = old.pools.iter().map(|pool| &pool.id).collect();
    if pool_ids.is_empty()
        || pool_ids.len() != evidence.manifest_pool_ids.len()
        || found != pool_ids
        || old.pools.len() != found.len()
    {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_CATALOG_SCOPE"));
    }
    let scope = crate::rpc::required_scope(&old)?
        .iter()
        .map(|id| key(id))
        .collect::<Result<BTreeSet<_>>>()?;
    if scope.is_empty() {
        return Err(err("STREAM_SCOPE_TRANSITION_ACCOUNT_SCOPE"));
    }
    Ok(scope)
}

pub(super) fn previous_scope(
    chain: &Chain,
    catalog: &AdmittedCatalog,
    evidence: &StreamEvidence,
    manifest: &BankManifest,
) -> Result<Option<BTreeSet<Pubkey>>> {
    if evidence.manifest_pool_ids.is_empty() {
        // Earlier evidence cannot authorize a projection. Accept only when
        // replaying the entire raw scope reproduces the committed digest.
        check_catalog(chain, catalog, evidence, manifest)?;
        return Ok(None);
    }
    committed_scope_projection(chain, catalog, evidence, manifest).map(Some)
}

/// Recover the complete committed account scope from a retained v2+ manifest.
/// A projection filters wider native rows before replaying the old Bank.
pub(crate) fn reconstruct_committed_scope(
    previous: &SnapshotRef,
    previous_evidence: &StreamEvidence,
    manifest: &BankManifest,
    scope: Option<&BTreeSet<Pubkey>>,
    max_accounts: usize,
    check: impl Fn() -> Result<()>,
) -> Result<CommittedBank> {
    check_manifest_identity(previous, previous_evidence, manifest, max_accounts, &check)?;
    if manifest.version < 2
        || manifest.native_writes.len() > max_accounts
        || manifest.expected_account_updates != manifest.native_writes.len() as u64
    {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_NATIVE_WRITES_REQUIRED"));
    }
    let parent = manifest.parent.anchor();
    let anchor = manifest.bank.anchor();
    let mut accounts = BTreeMap::new();
    for row in &manifest.parent_accounts {
        check()?;
        if let Some(scope) = scope {
            if !scope.contains(&key(&row.pubkey)?) {
                continue;
            }
        }
        let account = Arc::new(row.account()?);
        if !valid_version(&account.pubkey, &account, &parent)
            || accounts.insert(account.pubkey, account).is_some()
        {
            return Err(err("STREAM_SCOPE_TRANSITION_OLD_VERSION"));
        }
    }
    if scope.is_some_and(|scope| !accounts.keys().eq(scope.iter())) {
        return Err(err("STREAM_SCOPE_TRANSITION_ACCOUNT_SCOPE"));
    }
    let mut writes = BTreeMap::<Pubkey, Arc<AccountUpdate>>::new();
    let mut seen = BTreeSet::new();
    for row in &manifest.native_writes {
        check()?;
        if let Some(scope) = scope {
            if !scope.contains(&key(&row.pubkey)?) {
                continue;
            }
        }
        let account = Arc::new(row.account()?);
        if account.bank != anchor.bank
            || !seen.insert((account.pubkey, account.write_version))
            || accounts
                .get(&account.pubkey)
                .is_none_or(|before| before.write_version >= account.write_version)
        {
            return Err(err("STREAM_SCOPE_TRANSITION_OLD_VERSION"));
        }
        if writes
            .get(&account.pubkey)
            .is_none_or(|before| before.write_version < account.write_version)
        {
            writes.insert(account.pubkey, account);
        }
    }
    accounts.extend(writes);
    let bank = CommittedBank {
        bank: anchor.bank,
        blockhash: anchor.blockhash,
        block_height: None,
        block_time: None,
        parent,
        accounts,
        account_versions: BTreeMap::new(),
        transactions: BTreeMap::new(),
    };
    committed_state(previous_evidence, &bank, manifest, max_accounts, &check)?;
    Ok(bank)
}

fn check_manifest_identity(
    previous: &SnapshotRef,
    evidence: &StreamEvidence,
    manifest: &BankManifest,
    max_accounts: usize,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    check()?;
    if manifest.parent_accounts.len() > max_accounts || manifest.final_versions.len() > max_accounts
    {
        return Err(err("STREAM_SCOPE_TRANSITION_ACCOUNT_SCOPE"));
    }
    let block = &previous.block;
    if !matches!(manifest.version, 1..=5)
        || evidence.version != 1
        || evidence.kind != "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK"
        || evidence.wal_cursor == 0
        || evidence.source_id != manifest.source_id
        || evidence.session_id != manifest.session_id
        || evidence.catalog_identity != manifest.catalog_identity
        || evidence.bank_id != manifest.bank.bank_id
        || block.chain_key != manifest.chain_key
        || block.number_or_slot != manifest.bank.slot
        || block.hash != manifest.bank.blockhash
        || block.parent_hash != manifest.parent.blockhash
        || block.timestamp_ms != manifest.timestamp_ms
        || manifest.parent.slot >= manifest.bank.slot
        || hash(manifest)? != evidence.manifest_sha256
    {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_BANK_UNPROVEN"));
    }
    Ok(())
}

fn committed_state(
    evidence: &StreamEvidence,
    bank: &CommittedBank,
    manifest: &BankManifest,
    max_accounts: usize,
    check: &impl Fn() -> Result<()>,
) -> Result<BankAccountState> {
    let anchor = manifest.bank.anchor();
    if bank.bank != anchor.bank
        || bank.blockhash != anchor.blockhash
        || bank.parent != manifest.parent.anchor()
    {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_BANK_UNPROVEN"));
    }
    if bank.accounts.is_empty() || bank.accounts.len() > max_accounts {
        return Err(err("STREAM_SCOPE_TRANSITION_ACCOUNT_SCOPE"));
    }
    let mut matched = BTreeSet::new();
    for version in &manifest.final_versions {
        check()?;
        let id = key(&version.pubkey)?;
        let Some(account) = bank.accounts.get(&id) else {
            continue;
        };
        if !matched.insert(id)
            || !valid_version(&id, account, &anchor)
            || account.write_version != version.write_version
            || !hex::encode(account_fingerprint(account))
                .eq_ignore_ascii_case(&version.account_sha256)
        {
            return Err(err("STREAM_SCOPE_TRANSITION_OLD_VERSION"));
        }
    }
    if matched.len() != bank.accounts.len() {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_VERSION"));
    }
    let state = bank_account_state(&bank.accounts, check)?;
    if evidence.bank_account_state.as_ref() != Some(&state) {
        return Err(err("STREAM_SCOPE_TRANSITION_OLD_STATE_UNPROVEN"));
    }
    Ok(state)
}

fn valid_version(id: &Pubkey, account: &AccountUpdate, anchor: &BankAnchor) -> bool {
    account.pubkey == *id
        && !account.is_startup
        && (account.bank.slot < anchor.bank.slot || account.bank == anchor.bank)
}

fn same_contents(before: &AccountUpdate, after: &AccountUpdate) -> bool {
    before.owner == after.owner
        && before.lamports == after.lamports
        && before.executable == after.executable
        && before.rent_epoch == after.rent_epoch
        && before.data == after.data
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bank_manifest::{FinalVersion, ManifestAccount, ManifestAnchor},
        stream::{
            AccountCompletion, AccountSnapshotManifest, ParentBank, SourceSession,
            VersionedAccountSnapshot,
        },
    };
    use base64::{engine::general_purpose::STANDARD, Engine};
    use serde_json::json;
    use xone_domain::BlockRef;

    fn anchor(slot: u64, bank_id: u64, blockhash: &str) -> ManifestAnchor {
        ManifestAnchor {
            slot,
            bank_id,
            blockhash: blockhash.into(),
        }
    }

    fn row(n: u8, at: &ManifestAnchor, version: u64) -> ManifestAccount {
        ManifestAccount {
            pubkey: bs58::encode([n; 32]).into_string(),
            owner: bs58::encode([90; 32]).into_string(),
            lamports: u64::from(n),
            executable: false,
            rent_epoch: 1,
            write_slot: at.slot,
            write_bank_id: at.bank_id,
            write_version: version,
            data_base64: STANDARD.encode([n]),
            txn_signature_base64: None,
        }
    }

    fn rows(rows: &[ManifestAccount]) -> BTreeMap<Pubkey, Arc<AccountUpdate>> {
        rows.iter()
            .map(|row| {
                let account = row.account().unwrap();
                (account.pubkey, Arc::new(account))
            })
            .collect()
    }

    fn manifest(
        session: &str,
        parent: ManifestAnchor,
        bank: ManifestAnchor,
        accounts: Vec<ManifestAccount>,
    ) -> BankManifest {
        let final_versions = accounts
            .iter()
            .map(|row| FinalVersion {
                pubkey: row.pubkey.clone(),
                write_version: row.write_version,
                account_sha256: hex::encode(account_fingerprint(&row.account().unwrap())),
            })
            .collect();
        BankManifest {
            version: 2,
            chain_key: "solana:test".into(),
            genesis_hash: "genesis".into(),
            source_id: "native".into(),
            session_id: session.into(),
            catalog_identity: "catalog".into(),
            parent,
            bank,
            timestamp_ms: 100_000,
            parent_accounts: accounts,
            expected_account_updates: 0,
            final_versions,
            skipped_slots: Vec::new(),
            native_writes: Vec::new(),
            native_transactions: None,
        }
    }

    fn verified(manifest: BankManifest) -> VerifiedManifest {
        let accounts = rows(&manifest.parent_accounts);
        let source = SourceSession {
            source_id: manifest.source_id.clone(),
            session_id: manifest.session_id.clone(),
        };
        let parent = manifest.parent.anchor();
        let final_versions: BTreeMap<_, _> = accounts
            .iter()
            .map(|(id, row)| (*id, ExpectedAccountVersion::of(row)))
            .collect();
        VerifiedManifest {
            retained_bytes: 0,
            source_bytes: 0,
            native_writes: Vec::new(),
            scope: accounts.keys().copied().collect(),
            pool_ids: Vec::new(),
            completion: AccountCompletion::VersionedBankManifest {
                bank: manifest.bank.anchor().bank,
                parent: ParentBank {
                    slot: parent.bank.slot,
                    blockhash: parent.blockhash.clone(),
                },
                blockhash: manifest.bank.blockhash.clone(),
                expected_account_updates: 0,
                final_versions: final_versions.clone(),
                native_transactions: None,
            },
            parent: VersionedAccountSnapshot {
                source: source.clone(),
                anchor: parent.clone(),
                accounts,
            },
            parent_proof: AccountSnapshotManifest {
                source,
                anchor: parent,
                final_versions,
            },
            manifest,
        }
    }

    #[test]
    fn retains_only_shared_state_and_proves_each_sessions_native_versions() {
        let old_parent = anchor(9, 90, "previous");
        let old_manifest = manifest(
            "retired",
            old_parent.clone(),
            anchor(10, 100, "common"),
            vec![row(1, &old_parent, 170), row(2, &old_parent, 172)],
        );
        let previous = SnapshotRef {
            block: BlockRef {
                chain_key: old_manifest.chain_key.clone(),
                number_or_slot: 10,
                hash: "common".into(),
                parent_hash: "previous".into(),
                timestamp_ms: 100_000,
            },
            canonical_epoch: 1,
            journal_seq: 20,
            schema_version: 1,
            adapter_set_hash: "adapters".into(),
            online_generation: 1,
            scope_hash: "scope".into(),
            writer_epoch: 1,
            owner_service: "owner".into(),
            owner_assignment_version: 1,
        };
        let previous_evidence: StreamEvidence = serde_json::from_value(json!({
            "version": 1, "kind": "YELLOWSTONE_INDEPENDENT_VERSIONED_BANK", "source_id": "native",
            "session_id": "retired", "proto_commit": "projection", "bank_id": 100,
            "wal_generation": 1, "wal_cursor": 4, "wal_record_sha256": "receipt", "catalog_revision": 1,
            "catalog_identity": "catalog", "manifest_sha256": hash(&old_manifest).unwrap(),
            "bank_account_state": bank_account_state(&rows(&old_manifest.parent_accounts), || Ok(())).unwrap(),
        })).unwrap();
        let old = reconstruct_committed_scope(
            &previous,
            &previous_evidence,
            &old_manifest,
            None,
            4,
            || Ok(()),
        )
        .unwrap();
        let new_parent = anchor(10, 105, "common");
        let target = manifest(
            "new",
            new_parent.clone(),
            anchor(11, 110, "child"),
            vec![row(2, &new_parent, 0), row(3, &new_parent, 0)],
        );
        let next = verified(target.clone());
        let prove = |bank: &CommittedBank, next: &VerifiedManifest| {
            verify_parent_transition(
                &previous,
                &previous_evidence,
                bank,
                &old_manifest,
                next,
                4,
                || Ok(()),
            )
        };
        let proof = prove(&old, &next).unwrap();
        assert_eq!(proof.shared_count, 1);
        assert_ne!(
            proof.previous_accounts.scope_sha256,
            proof.parent_accounts.scope_sha256
        );
        assert_eq!(
            serde_json::from_value::<ScopeTransitionProof>(serde_json::to_value(&proof).unwrap())
                .unwrap(),
            proof
        );

        let mut different_contents = target.clone();
        different_contents.parent_accounts[0].lamports += 1;
        assert_eq!(
            prove(&old, &verified(different_contents)).unwrap_err().0,
            "STREAM_SCOPE_TRANSITION_SHARED_ACCOUNT_CONFLICT"
        );

        let mut wrong_parent_version = verified(target.clone());
        wrong_parent_version
            .parent_proof
            .final_versions
            .get_mut(&[2; 32])
            .unwrap()
            .write_version = 8;
        assert_eq!(
            prove(&old, &wrong_parent_version).unwrap_err().0,
            "STREAM_SCOPE_TRANSITION_PARENT_VERSION"
        );

        let mut wrong_old_version = old;
        Arc::make_mut(wrong_old_version.accounts.get_mut(&[2; 32]).unwrap()).write_version += 1;
        assert_eq!(
            prove(&wrong_old_version, &next).unwrap_err().0,
            "STREAM_SCOPE_TRANSITION_OLD_VERSION"
        );

        let mut no_shared = target;
        no_shared.parent_accounts[0] = row(4, &new_parent, 0);
        let old = reconstruct_committed_scope(
            &previous,
            &previous_evidence,
            &old_manifest,
            None,
            4,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(
            prove(&old, &verified(no_shared)).unwrap_err().0,
            "STREAM_SCOPE_TRANSITION_NO_SHARED_ACCOUNTS"
        );
    }
}
