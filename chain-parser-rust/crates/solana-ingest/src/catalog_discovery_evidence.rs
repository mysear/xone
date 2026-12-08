use super::{
    catalog_discovery_static_window::{refreshed_static_pool, validate_window_replacement},
    native_pool_account, reconstruct_probe_bank, DiscoveryFamily, Parser, QualifiedPool, Store,
};
use crate::{
    bank_manifest::{AdmittedCatalog, BankManifest},
    rpc::{self, FinalizedBankWitness},
    stream::{BankId, SourceSession},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, path::Path};
use xone_config::{Chain, ConfigSnapshot, PoolConfig, SolanaCatalogDiscovery, YellowstoneConfig};
use xone_domain::{err, hash, Result, Snapshot};

const BUDGET_KEY: &[u8] = b"scope/discovery-evidence/budget/v1";
const METADATA_OVERHEAD: usize = 64 << 10;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EvidenceMetadata {
    version: u32,
    catalog: AdmittedCatalog,
    operator_identity: String,
    template_pool_id: String,
    previously_discovered: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    static_window_originals: Vec<PoolConfig>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    static_window: bool,
    policy: QualificationPolicy,
    pool: PoolConfig,
    source_id: String,
    session_id: String,
    bank: BankId,
    finalized: FinalizedBankWitness,
    native_manifest_sha256: String,
    raw_sha256: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QualificationPolicy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    discovery: Option<SolanaCatalogDiscovery>,
    explicit: bool,
    finalized_providers: Vec<String>,
    require_native_transactions: bool,
    require_native_receipts: bool,
    require_native_receipt_details: bool,
}

impl EvidenceMetadata {
    fn validated_template(&self) -> Result<&PoolConfig> {
        let invalid = || err("SOLANA_DISCOVERY_EVIDENCE_BINDING");
        let mut operator_catalog = self.catalog.clone();
        for id in &self.previously_discovered {
            let index = operator_catalog
                .pools
                .iter()
                .position(|pool| pool.id == *id)
                .ok_or_else(invalid)?;
            operator_catalog.pools.remove(index);
        }
        for original in &self.static_window_originals {
            let active = operator_catalog
                .pools
                .iter_mut()
                .find(|pool| pool.id == original.id)
                .ok_or_else(invalid)?;
            validate_window_replacement(original, active)?;
            *active = original.clone();
        }
        if operator_catalog.identity()? != self.operator_identity
            || !self
                .policy
                .finalized_providers
                .contains(&self.finalized.source_sha256)
        {
            return Err(invalid());
        }
        let template = self
            .catalog
            .pools
            .iter()
            .find(|pool| {
                pool.id == self.template_pool_id && !self.previously_discovered.contains(&pool.id)
            })
            .ok_or_else(invalid)?;
        if self.static_window {
            validate_window_replacement(template, &self.pool)?;
            return Ok(template);
        }
        let family = DiscoveryFamily::from_template(template)?;
        for (id, pair, explicit) in self
            .policy
            .discovery
            .as_ref()
            .ok_or_else(invalid)?
            .candidates()
        {
            if id == template.id
                && pair[0] == self.pool.token0
                && pair[1] == self.pool.token1
                && explicit.is_some() == self.policy.explicit
            {
                let matching = match explicit {
                    Some(pool) => pool == self.pool.id,
                    None => family.pool_id(template, pair)? == self.pool.id,
                };
                if matching {
                    return Ok(template);
                }
            }
        }
        Err(invalid())
    }
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EvidenceBudget {
    pools: BTreeMap<String, EvidenceAllocation>,
    bytes: usize,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct EvidenceAllocation {
    bytes: usize,
    slot: u64,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryExport {
    retained: String,
    evidence: EvidenceMetadata,
    native_manifest_base64: String,
}

pub(super) struct DiscoveryEvidence {
    metadata: EvidenceMetadata,
    manifest_bytes: Vec<u8>,
}

fn key(pool: &str, phase: &str, component: &str) -> String {
    format!("scope/discovery-evidence/v1/{pool}/{phase}/{component}")
}

impl DiscoveryEvidence {
    pub(super) fn new(
        qualified: &QualifiedPool,
        catalog: AdmittedCatalog,
        template_pool_id: &str,
        manifest: &BankManifest,
        operator_identity: String,
        manifest_bytes: Vec<u8>,
        previously_discovered: Vec<String>,
        cfg: &YellowstoneConfig,
        explicit: bool,
        static_window_originals: Vec<PoolConfig>,
    ) -> Result<Self> {
        if catalog.identity()? != manifest.catalog_identity {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_IDENTITY"));
        }
        let metadata = EvidenceMetadata {
            version: 1,
            catalog,
            operator_identity,
            template_pool_id: template_pool_id.into(),
            previously_discovered,
            static_window_originals,
            static_window: qualified.static_window,
            policy: QualificationPolicy {
                discovery: cfg.catalog_discovery.clone(),
                explicit,
                finalized_providers: cfg
                    .finalized_witness_rpc_urls
                    .iter()
                    .map(|url| rpc::source_fingerprint(url))
                    .collect(),
                require_native_transactions: cfg.require_native_transaction_witness,
                require_native_receipts: cfg.require_native_receipt_witness,
                require_native_receipt_details: cfg.require_native_receipt_details_witness,
            },
            pool: qualified.pool.clone(),
            source_id: manifest.source_id.clone(),
            session_id: manifest.session_id.clone(),
            bank: manifest.bank.anchor().bank,
            finalized: qualified.finalized.clone(),
            native_manifest_sha256: qualified.native_manifest_sha256.clone(),
            raw_sha256: hex::encode(Sha256::digest(&manifest_bytes)),
        };
        metadata.validated_template()?;
        Ok(Self {
            metadata,
            manifest_bytes,
        })
    }

    pub(super) fn stage(
        self,
        db: &Store,
        pool: &str,
        active: &BTreeMap<String, QualifiedPool>,
        cfg: &YellowstoneConfig,
        batch: &mut WriteBatch,
    ) -> Result<()> {
        let first = db
            .db
            .get(key(pool, "first", "metadata"))
            .map_err(|_| err("ROCKSDB_READ"))?
            .is_none();
        let phase = if first { "first" } else { "latest" };
        let metadata_key = key(pool, phase, "metadata");
        let raw_key = key(pool, phase, "raw");
        let old_metadata = db.db.get(&metadata_key).map_err(|_| err("ROCKSDB_READ"))?;
        let old_raw = db
            .db
            .get_pinned(&raw_key)
            .map_err(|_| err("ROCKSDB_READ"))?;
        if old_metadata.is_some() != old_raw.is_some() {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_BINDING"));
        }
        let mut budget = db
            .db
            .get(BUDGET_KEY)
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|bytes| {
                serde_json::from_slice::<EvidenceBudget>(&bytes)
                    .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_BINDING"))
            })
            .transpose()?
            .unwrap_or_default();
        let encoded = serde_json::to_vec(&self.metadata)
            .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?;
        if self.manifest_bytes.len() > cfg.max_manifest_bytes
            || encoded.len() > cfg.max_manifest_bytes.saturating_add(METADATA_OVERHEAD)
        {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_LIMIT"));
        }
        let previous =
            old_metadata.as_ref().map_or(0, Vec::len) + old_raw.as_ref().map_or(0, |raw| raw.len());
        let invalid = || err("SOLANA_DISCOVERY_EVIDENCE_BINDING");
        let limit = || err("SOLANA_DISCOVERY_EVIDENCE_LIMIT");
        if first == budget.pools.contains_key(pool) {
            return Err(invalid());
        }
        let bytes = encoded
            .len()
            .checked_add(self.manifest_bytes.len())
            .ok_or_else(limit)?;
        budget.bytes = budget
            .bytes
            .checked_sub(previous)
            .ok_or_else(invalid)?
            .checked_add(bytes)
            .ok_or_else(limit)?;
        let allocation = budget.pools.entry(pool.into()).or_default();
        allocation.bytes = allocation
            .bytes
            .checked_sub(previous)
            .ok_or_else(invalid)?
            .checked_add(bytes)
            .ok_or_else(limit)?;
        allocation.slot = self.metadata.finalized.slot;
        // Protect active proofs. Older operator scopes can retire without
        // permanently blocking discovery under the current catalog budget.
        while budget.pools.len() > cfg.max_catalog_pools || budget.bytes > cfg.max_wal_bytes {
            let victim = budget
                .pools
                .iter()
                .filter(|(id, _)| !active.contains_key(*id))
                .min_by_key(|(_, allocation)| allocation.slot)
                .map(|(id, allocation)| (id.clone(), allocation.bytes))
                .ok_or_else(limit)?;
            budget.pools.remove(&victim.0);
            budget.bytes = budget.bytes.checked_sub(victim.1).ok_or_else(invalid)?;
            for phase in ["first", "latest"] {
                batch.delete(key(&victim.0, phase, "metadata"));
                batch.delete(key(&victim.0, phase, "raw"));
            }
        }
        batch.put(metadata_key, encoded);
        batch.put(raw_key, self.manifest_bytes);
        batch.put(
            BUDGET_KEY,
            serde_json::to_vec(&budget).map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?,
        );
        Ok(())
    }
}

impl Parser {
    pub(in crate::service) fn has_discovery_evidence(
        &self,
        chain: &Chain,
        pool: &str,
    ) -> Result<bool> {
        let db = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        if db.is_uncertain() {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        Ok(db
            .db
            .get(key(pool, "first", "metadata"))
            .map_err(|_| err("ROCKSDB_READ"))?
            .is_some())
    }

    pub(in crate::service) fn read_discovery_evidence(
        &self,
        chain_key: &str,
        pool: &str,
        phase: &str,
    ) -> Result<Vec<u8>> {
        if !matches!(phase, "first" | "latest")
            || xone_domain::raydium::validate_pubkey(pool).is_err()
        {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_REQUEST"));
        }
        let chain = self
            .config
            .config
            .chains
            .iter()
            .find(|chain| chain.key == chain_key)
            .ok_or_else(|| err("UNKNOWN_CHAIN"))?;
        let cfg = self
            .config
            .config
            .yellowstone
            .get(chain_key)
            .ok_or_else(|| err("SOLANA_DISCOVERY_EVIDENCE_NOT_FOUND"))?;
        let (selected, metadata, raw) = {
            let db = self.stores[chain_key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            if db.is_uncertain() {
                return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
            }
            let find = |phase| {
                db.db
                    .get(key(pool, phase, "metadata"))
                    .map_err(|_| err("ROCKSDB_READ"))
            };
            let (selected, metadata) = match find(phase)? {
                Some(metadata) => (phase, metadata),
                None if phase == "latest" => (
                    "first",
                    find("first")?.ok_or_else(|| err("SOLANA_DISCOVERY_EVIDENCE_NOT_FOUND"))?,
                ),
                None => return Err(err("SOLANA_DISCOVERY_EVIDENCE_NOT_FOUND")),
            };
            let raw = db
                .db
                .get_pinned(key(pool, selected, "raw"))
                .map_err(|_| err("ROCKSDB_READ"))?
                .ok_or_else(|| err("SOLANA_DISCOVERY_EVIDENCE_BINDING"))?;
            if raw.len() > cfg.max_manifest_bytes
                || metadata.len() > cfg.max_manifest_bytes.saturating_add(METADATA_OVERHEAD)
            {
                return Err(err("SOLANA_DISCOVERY_EVIDENCE_LIMIT"));
            }
            (selected, metadata, raw.to_vec())
        };
        let evidence: EvidenceMetadata = serde_json::from_slice(&metadata)
            .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?;
        if evidence.pool.id != pool {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_BINDING"));
        }
        verify_receipt(chain, cfg, &evidence, &raw)?;
        let response = serde_json::to_vec(&DiscoveryExport {
            retained: selected.into(),
            evidence,
            native_manifest_base64: STANDARD.encode(raw),
        })
        .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?;
        if response.len() > export_limit(cfg) {
            return Err(err("SOLANA_DISCOVERY_EVIDENCE_LIMIT"));
        }
        Ok(response)
    }
}

fn export_limit(cfg: &YellowstoneConfig) -> usize {
    cfg.max_manifest_bytes
        .saturating_mul(3)
        .saturating_add(METADATA_OVERHEAD)
}

fn verify_receipt(
    chain: &Chain,
    cfg: &YellowstoneConfig,
    evidence: &EvidenceMetadata,
    raw: &[u8],
) -> Result<Snapshot> {
    let invalid = || err("SOLANA_DISCOVERY_EVIDENCE_BINDING");
    if evidence.version != 1
        || evidence.catalog.chain_key != chain.key
        || evidence.raw_sha256 != hex::encode(Sha256::digest(raw))
    {
        return Err(invalid());
    }
    let template = evidence.validated_template()?;
    let mut probe = evidence.catalog.chain(chain);
    probe.pools = vec![evidence.pool.clone()];
    let source = SourceSession {
        source_id: evidence.source_id.clone(),
        session_id: evidence.session_id.clone(),
    };
    let mut proof =
        BankManifest::load_bytes(raw, cfg, &probe, &evidence.catalog, &source, &evidence.bank)?;
    let bank = reconstruct_probe_bank(&mut proof)?;
    let policy = &evidence.policy;
    if evidence.native_manifest_sha256 != hash(&proof.manifest)?
        || policy.require_native_transactions && proof.manifest.native_transactions.is_none()
        || policy.require_native_receipts && proof.manifest.version < 4
        || policy.require_native_receipt_details && proof.manifest.version < 5
        || !evidence.finalized.matches_bank(
            bank.bank.slot,
            &bank.blockhash,
            bank.parent.bank.slot,
            &bank.parent.blockhash,
        )
    {
        return Err(invalid());
    }
    let account = native_pool_account(&bank, &evidence.pool.id)?;
    if evidence.static_window {
        if refreshed_static_pool(&evidence.pool, &account)?.is_some() {
            return Err(invalid());
        }
    } else {
        let family = DiscoveryFamily::from_template(template)?;
        let pair = [evidence.pool.token0.clone(), evidence.pool.token1.clone()];
        let mut derived = family.build(
            template,
            &pair,
            &evidence.pool.id,
            policy.explicit,
            &account,
        )?;
        family.retain_window(&evidence.pool, &mut derived, &account)?;
        derived.fee_numerator = evidence.pool.fee_numerator;
        if hash(&derived)? != hash(&evidence.pool)? {
            return Err(invalid());
        }
    }
    let snapshot = rpc::snapshot_from_bank(&probe, &bank, proof.manifest.timestamp_ms)?;
    snapshot.validate(&chain.owner_service, chain.assignment_version)?;
    if !evidence.static_window && snapshot.pools[0].fee_numerator != evidence.pool.fee_numerator {
        return Err(invalid());
    }
    Ok(snapshot)
}

/// Rebuild discovery qualification from an exported report without opening an owner store.
pub fn verify_discovery_export(
    config: &ConfigSnapshot,
    chain_key: &str,
    path: &Path,
    checksum: &str,
) -> Result<String> {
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
        .ok_or_else(|| err("SOLANA_DISCOVERY_EVIDENCE_NOT_FOUND"))?;
    let bytes = crate::bank_manifest::read_bounded_bytes(path, export_limit(cfg))?;
    if checksum != hex::encode(Sha256::digest(&bytes)) {
        return Err(err("SOLANA_DISCOVERY_EXPORT_CHECKSUM"));
    }
    let export: DiscoveryExport =
        serde_json::from_slice(&bytes).map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?;
    if !matches!(export.retained.as_str(), "first" | "latest") {
        return Err(err("SOLANA_DISCOVERY_EVIDENCE_REQUEST"));
    }
    let raw = STANDARD
        .decode(export.native_manifest_base64)
        .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))?;
    let snapshot = verify_receipt(chain, cfg, &export.evidence, &raw)?;
    serde_json::to_string(&json!({
        "scope":"offline-native-discovery-bank", "retained":export.retained,
        "export_sha256":checksum, "raw_native_manifest_sha256":export.evidence.raw_sha256,
        "recorded_finalized_witness":export.evidence.finalized, "snapshot":snapshot,
    }))
    .map_err(|_| err("SOLANA_DISCOVERY_EVIDENCE_ENCODING"))
}
