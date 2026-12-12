//! RPC supplies addresses and prospective dependencies. Qualification reads all
//! of them from one native frozen Bank before the normal stream can request them.
#[path = "catalog_discovery_clmm.rs"]
mod catalog_discovery_clmm;
#[path = "catalog_discovery_cpmm.rs"]
mod catalog_discovery_cpmm;
#[path = "catalog_discovery_evidence.rs"]
mod catalog_discovery_evidence;
#[path = "catalog_discovery_orca.rs"]
mod catalog_discovery_orca;
#[path = "catalog_discovery_static_window.rs"]
mod catalog_discovery_static_window;
pub use catalog_discovery_evidence::verify_discovery_export;

use super::{normal_stream::SourceRegistration, Parser, Store};
use crate::{
    bank_manifest::{AdmittedCatalog, BankManifest, VerifiedManifest},
    raydium::{pda, pubkey, RpcAccount},
    rpc::{self, FinalizedBankWitness, Rpc},
    stream::{AccountCompletion, BankId, CommittedBank, ExpectedAccountVersion, SourceSession},
};
use catalog_discovery_evidence::DiscoveryEvidence;
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{sync::watch, time::Instant};
use xone_config::{
    Chain, PoolConfig, SolanaCatalogDiscovery, YellowstoneConfig, YellowstoneSourceConfig,
};
use xone_domain::{err, hash, Result};
use xone_observability::now_ms;

const CATALOG_KEY: &[u8] = b"scope/discovered-cpmm/v1";

// The history worker can request a probe, never supply a PoolConfig or balances.
pub(crate) fn history_targets(
    config: &xone_config::ConfigSnapshot,
    chain: &Chain,
) -> Result<BTreeMap<String, (usize, &'static str)>> {
    let mut targets = BTreeMap::new();
    let Some(cfg) = config.config.yellowstone.get(&chain.key) else {
        return Ok(targets);
    };
    let Some(policy) = &cfg.catalog_discovery else {
        return Ok(targets);
    };
    let catalog = AdmittedCatalog::load(&config.resolve(&cfg.catalog_file), chain, cfg)?;
    for (index, (template_id, pair, explicit)) in policy.candidates().enumerate() {
        let template = catalog.pools.iter().find(|pool| pool.id == template_id)
            .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
        let family = DiscoveryFamily::from_template(template)?;
        let program = match family {
            DiscoveryFamily::Cpmm => rpc::CPMM_PROGRAM,
            DiscoveryFamily::Clmm => crate::raydium_clmm::PROGRAM_ID,
            DiscoveryFamily::Whirlpool => crate::orca::PROGRAM_ID,
        };
        let id = match explicit {
            Some(id) => id.to_owned(),
            None => family.pool_id(template, pair)?,
        };
        targets.insert(id, (index, program));
    }
    Ok(targets)
}
const POOL_DISCRIMINATOR: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const POOL_SIZE: usize = 637;
const MAX_SCOUT_DIRECTORY_ENTRIES: usize = 65_536;
static SCOUT_NONCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct RuntimeCatalog {
    pub catalog: AdmittedCatalog,
    pub operator_identity: String,
    pub discovered: BTreeMap<String, u64>,
    pub static_windows: BTreeMap<String, u64>,
    pub pending_windows: BTreeSet<String>,
    static_window_originals: Vec<PoolConfig>,
}

impl RuntimeCatalog {
    pub(super) fn tracked_pool_slots(&self) -> BTreeMap<String, u64> {
        let mut tracked = self.discovered.clone();
        tracked.extend(
            self.static_windows
                .iter()
                .map(|(id, slot)| (id.clone(), *slot)),
        );
        for id in &self.pending_windows {
            // Keep the pool in the subscription while blocking cached publication.
            tracked.insert(id.clone(), u64::MAX);
        }
        tracked
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QualifiedPool {
    pool: PoolConfig,
    native_manifest_sha256: String,
    finalized: FinalizedBankWitness,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    static_window: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PendingWindow {
    source_id: String,
    observed_slot: u64,
    previous_sha256: String,
    next: PoolConfig,
}

struct CandidateProbe<'a> {
    catalog: &'a AdmittedCatalog,
    source: &'a YellowstoneSourceConfig,
    target: &'a Chain,
    template: &'a PoolConfig,
    pool: PoolConfig,
    from_slot: u64,
    explicit: bool,
    static_window: bool,
}

struct ProvenCandidate {
    qualified: QualifiedPool,
    manifest: BankManifest,
    manifest_bytes: Vec<u8>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryCatalog {
    operator_identity: String,
    policy_identity: String,
    pools: BTreeMap<String, QualifiedPool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pending_windows: BTreeMap<String, PendingWindow>,
}

impl DiscoveryCatalog {
    fn load(db: &Store, operator_identity: &str, policy_identity: &str) -> Result<Self> {
        if db.is_uncertain() {
            return Err(err("OWNER_REOPEN_RECONCILE_REQUIRED"));
        }
        let catalog = db
            .db
            .get(CATALOG_KEY)
            .map_err(|_| err("ROCKSDB_READ"))?
            .map(|bytes| {
                serde_json::from_slice::<Self>(&bytes)
                    .map_err(|_| err("SOLANA_DISCOVERY_CATALOG_ENCODING"))
            })
            .transpose()?;
        if let Some(catalog) = catalog.filter(|catalog| {
            catalog.operator_identity == operator_identity
                && catalog.policy_identity == policy_identity
        }) {
            return Ok(catalog);
        }
        Ok(Self {
            operator_identity: operator_identity.into(),
            policy_identity: policy_identity.into(),
            ..Self::default()
        })
    }

    fn persist(
        &self,
        db: &mut Store,
        id: &str,
        evidence: DiscoveryEvidence,
        cfg: &YellowstoneConfig,
    ) -> Result<()> {
        let mut batch = WriteBatch::default();
        evidence.stage(db, id, &self.pools, cfg, &mut batch)?;
        self.write(db, batch)
    }

    fn write(&self, db: &mut Store, mut batch: WriteBatch) -> Result<()> {
        batch.put(
            CATALOG_KEY,
            serde_json::to_vec(self).map_err(|_| err("SOLANA_DISCOVERY_CATALOG_ENCODING"))?,
        );
        db.owner_write(batch)
    }
}

fn policy_identity(cfg: &YellowstoneConfig) -> Result<String> {
    hash(&(&cfg.catalog_discovery, &cfg.finalized_witness_rpc_urls))
}

impl Parser {
    pub(super) fn load_runtime_catalog(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
    ) -> Result<RuntimeCatalog> {
        let mut catalog =
            AdmittedCatalog::load(&self.config.resolve(&cfg.catalog_file), chain, cfg)?;
        let operator_identity = catalog.identity()?;
        let mut discovered = BTreeMap::new();
        let mut static_windows = BTreeMap::new();
        let mut pending_windows = BTreeSet::new();
        let mut static_window_originals = Vec::new();
        if !cfg.finalized_witness_rpc_urls.is_empty() {
            let db = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let overlay = DiscoveryCatalog::load(&db, &operator_identity, &policy_identity(cfg)?)?;
            let dynamic_count = overlay
                .pools
                .values()
                .filter(|pool| !pool.static_window)
                .count();
            if dynamic_count
                > cfg
                    .catalog_discovery
                    .as_ref()
                    .map_or(0, |policy| policy.max_dynamic_pools)
                || catalog.pools.len().saturating_add(dynamic_count) > cfg.max_catalog_pools
                || overlay.pending_windows.len() > catalog.pools.len()
            {
                return Err(err("SOLANA_DISCOVERY_CATALOG_LIMIT"));
            }
            for (id, qualified) in overlay.pools {
                if id != qualified.pool.id {
                    return Err(err("SOLANA_DISCOVERY_CATALOG_CONFLICT"));
                }
                if qualified.static_window {
                    let original = catalog
                        .pools
                        .iter_mut()
                        .find(|pool| pool.id == id)
                        .ok_or_else(|| err("SOLANA_DISCOVERY_CATALOG_CONFLICT"))?;
                    catalog_discovery_static_window::validate_window_replacement(
                        original,
                        &qualified.pool,
                    )?;
                    static_window_originals.push(original.clone());
                    *original = qualified.pool;
                    static_windows.insert(id, qualified.finalized.slot);
                } else {
                    if catalog.pools.iter().any(|pool| pool.id == id) {
                        return Err(err("SOLANA_DISCOVERY_CATALOG_CONFLICT"));
                    }
                    discovered.insert(id, qualified.finalized.slot);
                    catalog.pools.push(qualified.pool);
                }
            }
            pending_windows.extend(overlay.pending_windows.into_keys());
        }
        Ok(RuntimeCatalog {
            catalog,
            operator_identity,
            discovered,
            static_windows,
            pending_windows,
            static_window_originals,
        })
    }

    pub(super) async fn run_catalog_discovery(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        mut stop: watch::Receiver<bool>,
    ) {
        if cfg.finalized_witness_rpc_urls.is_empty() {
            return;
        }
        let policy = cfg.catalog_discovery.as_ref();
        let candidates = policy
            .into_iter()
            .flat_map(SolanaCatalogDiscovery::candidates)
            .collect::<Vec<_>>();
        let interval = policy.map_or(cfg.reconnect_delay_ms.clamp(100, 1_000), |policy| {
            policy.interval_ms
        });
        let mut schedule = crate::history_queue::CatalogSchedule::default();
        let mut pending_after = None;
        let mut static_first = true;
        loop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|closed| *closed) => return,
                _ = tokio::time::sleep(Duration::from_millis(interval)) => {},
            }
            let check_static = static_first || candidates.is_empty();
            static_first = !static_first;
            let work = async {
                if check_static
                    && self
                        .recover_static_window(chain, cfg, &mut pending_after)
                        .await?
                {
                    return Ok(());
                }
                // One probe per tick. Alternate hints with ordinary catalog
                // polling, which also retries failed probes after RPC outages.
                let index = schedule.next(
                    candidates.len(),
                    |requested| {
                        let status = self.stream_status(&chain.key)?;
                        if status.phase == "LIVE"
                            && status.session_committed
                            && status.published_bank_slot.is_some()
                        {
                            self.history.catalog_request(&chain.key, requested)
                        } else {
                            Ok(None)
                        }
                    },
                    |error| {
                        self.logger.event(
                            "warn",
                            "solana_history_catalog_request_deferred",
                            json!({"chain_key":chain.key, "error_code":error.0}),
                        );
                    },
                );
                if let Some((policy, index)) = policy.zip(index) {
                    self.discover_pool(chain, cfg, policy, candidates[index]).await?;
                }
                Ok::<(), xone_domain::Error>(())
            };
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|closed| *closed) => return,
                result = work => result,
            };
            if let Err(error) = result {
                self.logger.event(
                    "warn",
                    "solana_catalog_discovery_deferred",
                    json!({
                        "chain_key":chain.key, "error_code":error.0,
                    }),
                );
            }
        }
    }

    async fn discover_pool(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        policy: &SolanaCatalogDiscovery,
        (template_id, pair, explicit_id): (&str, &[String; 2], Option<&str>),
    ) -> Result<()> {
        let status = self.stream_status(&chain.key)?;
        let Some(floor) = status
            .published_bank_slot
            .filter(|_| status.session_committed && status.phase == "LIVE")
        else {
            return Ok(());
        };
        let primary = cfg.primary_source();
        let source = std::iter::once(&primary)
            .chain(&cfg.failover_sources)
            .find(|source| source.source_id == status.source_id)
            .ok_or_else(|| err("SOLANA_DISCOVERY_SOURCE_CHANGED"))?;
        let runtime = self.load_runtime_catalog(chain, cfg)?;
        let tracked = runtime.tracked_pool_slots();
        let RuntimeCatalog {
            catalog,
            operator_identity,
            discovered,
            static_window_originals,
            ..
        } = runtime;
        let template = catalog
            .pools
            .iter()
            .find(|pool| pool.id == template_id && !discovered.contains_key(&pool.id))
            .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
        let target = self.scope_target(chain, &catalog.chain(chain), &tracked)?;
        if !target.pools.iter().any(|pool| pool.id == template.id) {
            return Err(err("SOLANA_DISCOVERY_TEMPLATE_NOT_ACTIVE"));
        }
        let family = DiscoveryFamily::from_template(template)?;
        let id = match explicit_id {
            Some(id) => id.to_owned(),
            None => family.pool_id(template, pair)?,
        };
        let previous = catalog.pools.iter().find(|known| known.id == id);
        if previous.is_some() && !discovered.contains_key(&id) {
            return Ok(());
        }
        if previous.is_none()
            && (discovered.len() >= policy.max_dynamic_pools
                || catalog.pools.len() >= cfg.max_catalog_pools)
        {
            return Ok(());
        }
        let Some((hint_slot, hint)) = self.discovery_hint(chain, cfg, &id, floor).await? else {
            return Ok(());
        };
        let mut pool = family.build(template, pair, &id, explicit_id.is_some(), &hint)?;
        if let Some(previous) = previous {
            family.retain_window(previous, &mut pool, &hint)?;
            pool.fee_numerator = previous.fee_numerator;
            if hash(previous)? == hash(&pool)? && self.has_discovery_evidence(chain, &id)? {
                return Ok(());
            }
        }

        let ProvenCandidate {
            qualified,
            manifest,
            manifest_bytes,
        } = self
            .qualify_candidate(
                chain,
                cfg,
                CandidateProbe {
                    catalog: &catalog,
                    source,
                    target: &target,
                    template,
                    pool,
                    from_slot: hint_slot,
                    explicit: explicit_id.is_some(),
                    static_window: false,
                },
            )
            .await?;

        let _actor = self.chain_actors[&chain.key].lock().await;
        let lease = self.writers[&chain.key]
            .lock()
            .await
            .as_ref()
            .map(|writer| writer.lease.clone());
        self.check_owner_authority(chain, lease.as_ref()).await?;
        let current = self.load_runtime_catalog(chain, cfg)?;
        if current.operator_identity != operator_identity
            || self.stream_status(&chain.key)?.source_id != source.source_id
        {
            return Ok(());
        }
        // Validate the actual effective catalog before making it visible to the owner.
        let mut effective = current.catalog;
        if let Some(previous) = effective.pools.iter_mut().find(|pool| pool.id == id) {
            let Some(slot) = current.discovered.get(&id) else {
                return Ok(());
            };
            if qualified.finalized.slot <= *slot {
                return Ok(());
            }
            *previous = qualified.pool.clone();
        } else {
            if current.discovered.len() >= policy.max_dynamic_pools
                || effective.pools.len() >= cfg.max_catalog_pools
            {
                return Ok(());
            }
            effective.pools.push(qualified.pool.clone());
        }
        self.validate_admitted_catalog(chain, &effective)?;
        if serde_json::to_vec(&effective)
            .map_err(|_| err("SOLANA_DISCOVERY_CATALOG_ENCODING"))?
            .len()
            > cfg.max_manifest_bytes
        {
            return Err(err("SOLANA_DISCOVERY_CATALOG_LIMIT"));
        }
        let mut db = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        let mut overlay = DiscoveryCatalog::load(&db, &operator_identity, &policy_identity(cfg)?)?;
        let id = qualified.pool.id.clone();
        let slot = qualified.finalized.slot;
        let evidence = DiscoveryEvidence::new(
            &qualified,
            catalog,
            template_id,
            &manifest,
            operator_identity,
            manifest_bytes,
            discovered.keys().cloned().collect(),
            cfg,
            explicit_id.is_some(),
            static_window_originals,
        )?;
        overlay.pools.insert(id.clone(), qualified);
        overlay.persist(&mut db, &id, evidence, cfg)?;
        self.logger.event(
            "info",
            "solana_catalog_pool_qualified",
            json!({
                "chain_key":chain.key, "pool_id":id, "bank_slot":slot,
            }),
        );
        Ok(())
    }

    async fn qualify_candidate(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        probe: CandidateProbe<'_>,
    ) -> Result<ProvenCandidate> {
        let mut probe_chain = probe.catalog.chain(chain);
        probe_chain.pools = vec![probe.pool.clone()];
        let witnessed_scope = rpc::required_scope(&probe_chain)?;
        let mut scope = rpc::required_scope(probe.target)?;
        scope.extend(witnessed_scope.iter().cloned());
        if scope.len() > cfg.max_stream_updates {
            return Err(err("SOLANA_DISCOVERY_ACCOUNT_LIMIT"));
        }
        let (proof, bank, manifest_bytes) = self
            .probe_discovery_bank(
                cfg,
                probe.source,
                probe.catalog,
                &probe_chain,
                probe.from_slot,
            )
            .await?;
        let timestamp_ms = proof.manifest.timestamp_ms;
        let now = now_ms();
        if timestamp_ms > now.saturating_add(30_000)
            || now.saturating_sub(timestamp_ms)
                > self.config.config.baseline_age_ms(&probe_chain.key)
        {
            return Err(err("SOLANA_DISCOVERY_BANK_STALE"));
        }
        let native_account = native_pool_account(&bank, &probe.pool.id)?;
        let mut native_pool = if probe.static_window {
            catalog_discovery_static_window::refreshed_static_pool(&probe.pool, &native_account)?
                .unwrap_or(probe.pool)
        } else {
            let family = DiscoveryFamily::from_template(probe.template)?;
            let pair = [probe.pool.token0.clone(), probe.pool.token1.clone()];
            let mut pool = family.build(
                probe.template,
                &pair,
                &probe.pool.id,
                probe.explicit,
                &native_account,
            )?;
            family.retain_window(&probe.pool, &mut pool, &native_account)?;
            pool
        };
        // Retain only a dependency window the independent native proof contains.
        probe_chain.pools[0] = native_pool.clone();
        if witnessed_scope != rpc::required_scope(&probe_chain)? {
            return Err(err("SOLANA_DISCOVERY_DEPENDENCIES_MOVED"));
        }
        let snapshot = rpc::snapshot_from_bank(&probe_chain, &bank, timestamp_ms)?;
        snapshot.validate(&chain.owner_service, chain.assignment_version)?;
        if !probe.static_window {
            native_pool.fee_numerator = snapshot.pools[0].fee_numerator;
        }
        let finalized = self
            .rpc
            .finalized_bank_witness(
                &cfg.finalized_witness_rpc_urls,
                &chain.genesis_hash,
                &bank,
                Instant::now()
                    + Duration::from_millis(cfg.connect_timeout_ms.min(cfg.idle_timeout_ms)),
            )
            .await?;
        Ok(ProvenCandidate {
            qualified: QualifiedPool {
                pool: native_pool,
                native_manifest_sha256: hash(&proof.manifest)?,
                finalized,
                static_window: probe.static_window,
            },
            manifest: proof.manifest,
            manifest_bytes,
        })
    }

    async fn discovery_hint(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        id: &str,
        floor: u64,
    ) -> Result<Option<(u64, RpcAccount)>> {
        let params =
            json!([id, {"encoding":"base64", "commitment":"finalized", "minContextSlot":floor}]);
        let rpc = Rpc {
            http: self.rpc.http.clone(),
            max_bytes: self.rpc.max_bytes.min(16 * 1024),
        };
        let urls = if chain.rpc_urls.is_empty() {
            &cfg.finalized_witness_rpc_urls
        } else {
            &chain.rpc_urls
        };
        let deadline = Instant::now() + Duration::from_millis(cfg.connect_timeout_ms);
        for (index, url) in urls.iter().enumerate() {
            let attempt = rpc::provider_deadline(deadline, urls.len() - index);
            if let Ok(Ok(reply)) =
                tokio::time::timeout_at(attempt, rpc.call(url, "getAccountInfo", params.clone()))
                    .await
            {
                let Some(slot) = reply["context"]["slot"]
                    .as_u64()
                    .filter(|slot| *slot >= floor)
                else {
                    continue;
                };
                let Some(value) = reply.get("value") else {
                    continue;
                };
                if value.is_null() {
                    return Ok(None);
                }
                if let Ok(account) = RpcAccount::decode(value) {
                    return Ok(Some((slot, account)));
                }
            }
        }
        Err(err("SOLANA_DISCOVERY_HINT_UNAVAILABLE"))
    }

    async fn probe_discovery_bank(
        &self,
        cfg: &YellowstoneConfig,
        source: &YellowstoneSourceConfig,
        catalog: &AdmittedCatalog,
        probe: &Chain,
        from: u64,
    ) -> Result<(VerifiedManifest, CommittedBank, Vec<u8>)> {
        let session = self.source_session_id(cfg, format!(
            "scout-{:x}-{:x}-{:x}",
            now_ms(),
            std::process::id(),
            SCOUT_NONCE.fetch_add(1, Ordering::Relaxed)
        ));
        let identity = catalog.identity()?;
        let request = SourceRegistration::open(
            self,
            probe,
            source,
            (catalog, &identity),
            &session,
            Some(from),
        )?;
        let source_session = SourceSession {
            source_id: source.source_id.clone(),
            session_id: session,
        };
        let directory = self.config.resolve(&source.manifest_directory);
        let deadline = Instant::now()
            + Duration::from_millis(
                cfg.connect_timeout_ms
                    .saturating_add(cfg.idle_timeout_ms)
                    .min(10_000),
            );
        let probe_inputs = Arc::new((cfg.clone(), probe.clone(), catalog.clone(), source_session));
        loop {
            let input = Arc::clone(&probe_inputs);
            let directory = directory.clone();
            let retention_pin = request.retention_pin();
            let read = tokio::task::spawn_blocking(
                move || -> Result<Option<(VerifiedManifest, CommittedBank, Vec<u8>)>> {
                    // The read can outlive the async timeout and registration.
                    let _retention_pin = retention_pin;
                    let (cfg, probe, catalog, source) = input.as_ref();
                    let Some((path, bank)) = latest_probe(&directory, &source.session_id, from)?
                    else {
                        return Ok(None);
                    };
                    let bytes =
                        crate::bank_manifest::read_bounded_bytes(&path, cfg.max_manifest_bytes)?;
                    let mut proof =
                        BankManifest::load_live_bytes(&bytes, cfg, probe, catalog, source, &bank)?;
                    let bank = reconstruct_probe_bank(&mut proof)?;
                    Ok(Some((proof, bank, bytes)))
                },
            );
            if let Some(proven) = tokio::time::timeout_at(deadline, read)
                .await
                .map_err(|_| err("SOLANA_DISCOVERY_NATIVE_BANK_UNAVAILABLE"))?
                .map_err(|_| err("SOLANA_DISCOVERY_NATIVE_BANK_READ"))??
            {
                return Ok(proven);
            }
            let retry = Instant::now() + Duration::from_millis(100);
            if retry >= deadline {
                return Err(err("SOLANA_DISCOVERY_NATIVE_BANK_UNAVAILABLE"));
            }
            tokio::time::sleep_until(retry).await;
        }
    }
}

fn native_pool_account(bank: &CommittedBank, id: &str) -> Result<RpcAccount> {
    let account = bank
        .accounts
        .get(&pubkey(id)?)
        .ok_or_else(|| err("SOLANA_DISCOVERY_POOL_ACCOUNT_MISSING"))?;
    Ok(RpcAccount {
        owner: bs58::encode(account.owner).into_string(),
        data: account.data.clone(),
        executable: account.executable,
        lamports: account.lamports,
    })
}

#[derive(Clone, Copy)]
enum DiscoveryFamily {
    Cpmm,
    Clmm,
    Whirlpool,
}

impl DiscoveryFamily {
    fn from_template(template: &PoolConfig) -> Result<Self> {
        match template.protocol.as_str() {
            xone_domain::raydium::PROFILE | xone_domain::raydium::LEGACY_PROFILE => Ok(Self::Cpmm),
            family if family.starts_with("raydium-clmm-") => Ok(Self::Clmm),
            family if family.starts_with("orca-whirlpools-") => Ok(Self::Whirlpool),
            _ => Err(err("SOLANA_DISCOVERY_TEMPLATE_PROTOCOL")),
        }
    }

    fn pool_id(self, template: &PoolConfig, pair: &[String; 2]) -> Result<String> {
        match self {
            Self::Cpmm => Ok(cpmm_candidate(template, pair)?.id),
            Self::Clmm => catalog_discovery_clmm::pool_id(template, pair),
            Self::Whirlpool => catalog_discovery_orca::pool_id(template, pair),
        }
    }

    fn build(
        self,
        template: &PoolConfig,
        pair: &[String; 2],
        id: &str,
        explicit: bool,
        account: &RpcAccount,
    ) -> Result<PoolConfig> {
        match self {
            Self::Cpmm if explicit && id != cpmm_candidate(template, pair)?.id => {
                catalog_discovery_cpmm::build(template, pair, id, account)
            }
            Self::Cpmm => {
                let pool = cpmm_candidate(template, pair)?;
                if pool.id != id || !cpmm_hint_matches(account, &pool) {
                    return Err(err("SOLANA_DISCOVERY_POOL_LAYOUT"));
                }
                Ok(pool)
            }
            Self::Clmm => catalog_discovery_clmm::build(template, pair, id, account),
            Self::Whirlpool => catalog_discovery_orca::build(template, pair, id, account),
        }
    }

    fn retain_window(
        self,
        old: &PoolConfig,
        candidate: &mut PoolConfig,
        account: &RpcAccount,
    ) -> Result<()> {
        match self {
            Self::Clmm if crate::raydium_clmm::refreshed_tick_window(old, account)?.is_none() => {
                if let (Some(old), Some(new)) = (&old.raydium_clmm, &mut candidate.raydium_clmm) {
                    new.tick_array_starts.clone_from(&old.tick_array_starts);
                }
            }
            Self::Whirlpool if crate::orca::refreshed_tick_window(old, account)?.is_none() => {
                if let (Some(old), Some(new)) = (&old.orca_whirlpool, &mut candidate.orca_whirlpool)
                {
                    new.tick_array_starts.clone_from(&old.tick_array_starts);
                }
            }
            _ => {}
        }
        Ok(())
    }
}

fn cpmm_hint_matches(account: &RpcAccount, pool: &PoolConfig) -> bool {
    let data = &account.data;
    if account.owner != rpc::CPMM_PROGRAM
        || account.executable
        || account.lamports == 0
        || data.len() != POOL_SIZE
        || data[..8] != POOL_DISCRIMINATOR
        || data[329] & 4 != 0
    {
        return false;
    }
    let key_at = |start| bs58::encode(&data[start..start + 32]).into_string();
    key_at(168) == pool.token0
        && key_at(200) == pool.token1
        && key_at(232) == rpc::TOKEN_PROGRAM
        && key_at(264) == rpc::TOKEN_PROGRAM
        && key_at(8) == pool.accounts[3]
        && key_at(72) == pool.accounts[1]
        && key_at(104) == pool.accounts[2]
}

fn cpmm_candidate(template: &PoolConfig, pair: &[String; 2]) -> Result<PoolConfig> {
    let config = template
        .accounts
        .get(3)
        .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
    let program = pubkey(rpc::CPMM_PROGRAM)?;
    let mint0 = pubkey(&pair[0])?;
    let mint1 = pubkey(&pair[1])?;
    let (id, _) = pda(&[b"pool", &pubkey(config)?, &mint0, &mint1], &program)?;
    let id_bytes = pubkey(&id)?;
    let vault0 = pda(&[b"pool_vault", &id_bytes, &mint0], &program)?.0;
    let vault1 = pda(&[b"pool_vault", &id_bytes, &mint1], &program)?.0;
    let mut pool = template.clone();
    pool.id = id.clone();
    pool.token0 = pair[0].clone();
    pool.token1 = pair[1].clone();
    pool.accounts = vec![
        id,
        vault0,
        vault1,
        config.clone(),
        pair[0].clone(),
        pair[1].clone(),
    ];
    crate::raydium::required_accounts(&pool)?;
    Ok(pool)
}

fn latest_probe(directory: &Path, session: &str, from: u64) -> Result<Option<(PathBuf, BankId)>> {
    let mut latest: Option<(PathBuf, BankId)> = None;
    for (index, entry) in std::fs::read_dir(directory)
        .map_err(|_| err("SOLANA_DISCOVERY_NATIVE_BANK_READ"))?
        .enumerate()
    {
        if index >= MAX_SCOUT_DIRECTORY_ENTRIES {
            return Err(err("SOLANA_DISCOVERY_NATIVE_DIRECTORY_LIMIT"));
        }
        let entry = entry.map_err(|_| err("SOLANA_DISCOVERY_NATIVE_BANK_READ"))?;
        let filename = entry.file_name();
        let Some((source, bank)) = filename
            .to_str()
            .and_then(crate::wal_segments::manifest_filename_key)
        else {
            continue;
        };
        if source == session
            && bank.slot >= from
            && latest.as_ref().is_none_or(|(_, old)| &bank > old)
        {
            latest = Some((entry.path(), bank));
        }
    }
    Ok(latest)
}

fn reconstruct_probe_bank(proof: &mut VerifiedManifest) -> Result<CommittedBank> {
    if proof.manifest.version < 2 {
        return Err(err("SOLANA_DISCOVERY_NATIVE_WRITES_REQUIRED"));
    }
    let AccountCompletion::VersionedBankManifest { final_versions, .. } = &proof.completion else {
        return Err(err("SOLANA_DISCOVERY_NATIVE_WRITES_REQUIRED"));
    };
    let bank = proof.manifest.bank.anchor();
    let mut accounts = std::mem::take(&mut proof.parent.accounts);
    if accounts.values().any(|account| {
        account.bank.slot > proof.parent.anchor.bank.slot
            || (account.bank.slot == proof.parent.anchor.bank.slot
                && account.bank != proof.parent.anchor.bank)
    }) {
        return Err(err("SOLANA_DISCOVERY_BANK_STATE_CONFLICT"));
    }
    for update in std::mem::take(&mut proof.native_writes) {
        if accounts.get(&update.pubkey).is_some_and(|prior| {
            prior.bank == bank.bank && prior.write_version >= update.write_version
        }) {
            continue;
        }
        accounts.insert(update.pubkey, Arc::new(update));
    }
    if accounts.len() != final_versions.len()
        || accounts.iter().any(|(key, account)| {
            final_versions.get(key) != Some(&ExpectedAccountVersion::of(account))
        })
    {
        return Err(err("SOLANA_DISCOVERY_BANK_STATE_CONFLICT"));
    }
    Ok(CommittedBank {
        bank: bank.bank,
        blockhash: bank.blockhash,
        parent: proof.parent.anchor.clone(),
        accounts,
        account_versions: BTreeMap::new(),
        transactions: BTreeMap::new(),
        block_height: None,
        block_time: None,
    })
}
