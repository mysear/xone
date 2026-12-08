//! RPC supplies addresses and prospective dependencies. Qualification reads all
//! of them from one native frozen Bank before the normal stream can request them.
use super::{normal_stream::SourceRegistration, Parser, Store};
use crate::{
    bank_manifest::{AdmittedCatalog, BankManifest, VerifiedManifest},
    raydium::{pda, pubkey, RpcAccount},
    rpc::{self, FinalizedBankWitness, Rpc},
    stream::{AccountCompletion, BankId, CommittedBank, ExpectedAccountVersion, SourceSession},
};
use rocksdb::WriteBatch;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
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
const POOL_DISCRIMINATOR: [u8; 8] = [247, 237, 227, 245, 215, 195, 222, 70];
const POOL_SIZE: usize = 637;
const MAX_SCOUT_DIRECTORY_ENTRIES: usize = 65_536;
static SCOUT_NONCE: AtomicU64 = AtomicU64::new(0);

pub(super) struct RuntimeCatalog {
    pub catalog: AdmittedCatalog,
    pub operator_identity: String,
    pub discovered: BTreeMap<String, u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct QualifiedPool {
    pool: PoolConfig,
    native_manifest_sha256: String,
    finalized: FinalizedBankWitness,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct DiscoveryCatalog {
    operator_identity: String,
    policy_identity: String,
    pools: BTreeMap<String, QualifiedPool>,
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

    fn persist(&self, db: &mut Store) -> Result<()> {
        let mut batch = WriteBatch::default();
        batch.put(
            CATALOG_KEY,
            serde_json::to_vec(self).map_err(|_| err("SOLANA_DISCOVERY_CATALOG_ENCODING"))?,
        );
        db.owner_write(batch)
    }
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
        if let Some(policy) = &cfg.catalog_discovery {
            let db = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let overlay = DiscoveryCatalog::load(
                &db,
                &operator_identity,
                &hash(&(policy, &cfg.finalized_witness_rpc_urls))?,
            )?;
            if overlay.pools.len() > policy.max_dynamic_pools
                || catalog.pools.len().saturating_add(overlay.pools.len()) > cfg.max_catalog_pools
            {
                return Err(err("SOLANA_DISCOVERY_CATALOG_LIMIT"));
            }
            for (id, qualified) in overlay.pools {
                if id != qualified.pool.id || catalog.pools.iter().any(|pool| pool.id == id) {
                    return Err(err("SOLANA_DISCOVERY_CATALOG_CONFLICT"));
                }
                discovered.insert(id, qualified.finalized.slot);
                catalog.pools.push(qualified.pool);
            }
        }
        Ok(RuntimeCatalog {
            catalog,
            operator_identity,
            discovered,
        })
    }

    pub(super) async fn run_catalog_discovery(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        mut stop: watch::Receiver<bool>,
    ) {
        let Some(policy) = &cfg.catalog_discovery else {
            return;
        };
        let mut pair_index = 0;
        loop {
            tokio::select! {
                biased;
                _ = stop.wait_for(|closed| *closed) => return,
                _ = tokio::time::sleep(Duration::from_millis(policy.interval_ms)) => {},
            }
            let index = pair_index;
            pair_index = (pair_index + 1) % policy.token_pairs.len();
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|closed| *closed) => return,
                result = self.discover_cpmm_pool(chain, cfg, policy, &policy.token_pairs[index]) => result,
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

    async fn discover_cpmm_pool(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        policy: &SolanaCatalogDiscovery,
        pair: &[String; 2],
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
        let RuntimeCatalog {
            catalog,
            operator_identity,
            discovered,
        } = self.load_runtime_catalog(chain, cfg)?;
        if discovered.len() >= policy.max_dynamic_pools
            || catalog.pools.len() >= cfg.max_catalog_pools
        {
            return Ok(());
        }
        let template = catalog
            .pools
            .iter()
            .find(|pool| {
                pool.id == policy.template_pool_id
                    && !discovered.contains_key(&pool.id)
                    && matches!(
                        pool.protocol.as_str(),
                        xone_domain::raydium::PROFILE | xone_domain::raydium::LEGACY_PROFILE
                    )
            })
            .ok_or_else(|| err("SOLANA_DISCOVERY_TEMPLATE"))?;
        let target = self.scope_target(chain, &catalog.chain(chain), &discovered)?;
        // The active template already budgets the locked program, Token program,
        // shared AMM config and Clock. A scout adds just the candidate dependencies.
        if !target.pools.iter().any(|pool| pool.id == template.id) {
            return Err(err("SOLANA_DISCOVERY_TEMPLATE_NOT_ACTIVE"));
        }
        let mut pool = cpmm_candidate(template, pair)?;
        if catalog.pools.iter().any(|known| known.id == pool.id) {
            return Ok(());
        }
        let Some(hint_slot) = self.cpmm_hint_slot(chain, cfg, &pool, floor).await? else {
            return Ok(());
        };

        let mut probe_chain = catalog.chain(chain);
        probe_chain.pools = vec![pool.clone()];
        let mut scope = rpc::required_scope(&target)?;
        scope.extend(rpc::required_scope(&probe_chain)?);
        if scope.len() > cfg.max_stream_updates {
            return Err(err("SOLANA_DISCOVERY_ACCOUNT_LIMIT"));
        }
        let (proof, bank) = self
            .probe_cpmm_bank(cfg, source, &catalog, &probe_chain, hint_slot)
            .await?;
        let timestamp_ms = proof.manifest.timestamp_ms;
        let now = now_ms();
        if timestamp_ms > now.saturating_add(30_000)
            || now.saturating_sub(timestamp_ms) > self.config.config.startup.max_baseline_age_ms
        {
            return Err(err("SOLANA_DISCOVERY_BANK_STALE"));
        }
        let snapshot = rpc::snapshot_from_bank(&probe_chain, &bank, timestamp_ms)?;
        snapshot.validate(&chain.owner_service, chain.assignment_version)?;
        pool.fee_numerator = snapshot.pools[0].fee_numerator;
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
        let qualified = QualifiedPool {
            pool,
            native_manifest_sha256: hash(&proof.manifest)?,
            finalized,
        };

        let _actor = self.chain_actors[&chain.key].lock().await;
        let lease = self.writers[&chain.key]
            .lock()
            .await
            .as_ref()
            .map(|writer| writer.lease.clone());
        self.check_owner_authority(chain, lease.as_ref()).await?;
        let current = self.load_runtime_catalog(chain, cfg)?;
        if current.operator_identity != operator_identity
            || current
                .catalog
                .pools
                .iter()
                .any(|p| p.id == qualified.pool.id)
            || current.discovered.len() >= policy.max_dynamic_pools
            || current.catalog.pools.len() >= cfg.max_catalog_pools
        {
            return Ok(());
        }
        // Validate the actual effective catalog before making it visible to the owner.
        let mut effective = current.catalog;
        effective.pools.push(qualified.pool.clone());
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
        let mut overlay = DiscoveryCatalog::load(
            &db,
            &operator_identity,
            &hash(&(policy, &cfg.finalized_witness_rpc_urls))?,
        )?;
        let id = qualified.pool.id.clone();
        let slot = qualified.finalized.slot;
        overlay.pools.insert(id.clone(), qualified);
        overlay.persist(&mut db)?;
        self.logger.event(
            "info",
            "solana_catalog_pool_qualified",
            json!({
                "chain_key":chain.key, "pool_id":id, "bank_slot":slot,
            }),
        );
        Ok(())
    }

    async fn cpmm_hint_slot(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        pool: &PoolConfig,
        floor: u64,
    ) -> Result<Option<u64>> {
        let params = json!([pool.id, {"encoding":"base64", "commitment":"finalized", "minContextSlot":floor}]);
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
                if cpmm_hint_matches(value, pool) {
                    return Ok(Some(slot));
                }
            }
        }
        Err(err("SOLANA_DISCOVERY_HINT_UNAVAILABLE"))
    }

    async fn probe_cpmm_bank(
        &self,
        cfg: &YellowstoneConfig,
        source: &YellowstoneSourceConfig,
        catalog: &AdmittedCatalog,
        probe: &Chain,
        from: u64,
    ) -> Result<(VerifiedManifest, CommittedBank)> {
        let session = format!(
            "scout-{:x}-{:x}-{:x}",
            now_ms(),
            std::process::id(),
            SCOUT_NONCE.fetch_add(1, Ordering::Relaxed)
        );
        let identity = catalog.identity()?;
        let _request = SourceRegistration::open(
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
            let read = tokio::task::spawn_blocking(
                move || -> Result<Option<(VerifiedManifest, CommittedBank)>> {
                    let (cfg, probe, catalog, source) = input.as_ref();
                    let Some((path, bank)) = latest_probe(&directory, &source.session_id, from)?
                    else {
                        return Ok(None);
                    };
                    let mut proof =
                        BankManifest::load_live(&path, cfg, probe, catalog, source, &bank)?;
                    let bank = reconstruct_probe_bank(&mut proof)?;
                    Ok(Some((proof, bank)))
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

fn cpmm_hint_matches(value: &Value, pool: &PoolConfig) -> bool {
    let Ok(account) = RpcAccount::decode(value) else {
        return false;
    };
    let data = account.data;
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
