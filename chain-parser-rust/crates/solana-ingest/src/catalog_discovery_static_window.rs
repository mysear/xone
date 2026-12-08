//! Recover an already approved CLMM pool when its native current tick leaves
//! the registered window. Only the tick array starts may change.
use super::*;

fn is_concentrated(pool: &PoolConfig) -> bool {
    pool.raydium_clmm.is_some() || pool.orca_whirlpool.is_some()
}

pub(super) fn refreshed_static_pool(
    pool: &PoolConfig,
    account: &RpcAccount,
) -> Result<Option<PoolConfig>> {
    let mut refreshed = pool.clone();
    if let Some(config) = &mut refreshed.raydium_clmm {
        if !(3..=7).contains(&config.tick_array_starts.len()) {
            return Err(err("RAYCLMM_CONFIG_PARAMETERS"));
        }
        let Some(window) = crate::raydium_clmm::refreshed_tick_window(pool, account)? else {
            return Ok(None);
        };
        config.tick_array_starts = window;
        crate::raydium_clmm::required_accounts(&refreshed)?;
    } else if let Some(config) = &mut refreshed.orca_whirlpool {
        if !(3..=7).contains(&config.tick_array_starts.len()) {
            return Err(err("ORCA_ARRAY_WINDOW_OR_BUDGET"));
        }
        let Some(window) = crate::orca::refreshed_tick_window(pool, account)? else {
            return Ok(None);
        };
        config.tick_array_starts = window;
        crate::orca::required_accounts(&refreshed)?;
    } else {
        return Err(err("SOLANA_STATIC_WINDOW_PROTOCOL"));
    }
    Ok(Some(refreshed))
}

pub(super) fn validate_window_replacement(
    original: &PoolConfig,
    replacement: &PoolConfig,
) -> Result<()> {
    let mut normalized = replacement.clone();
    match (&original.raydium_clmm, &original.orca_whirlpool) {
        (Some(original), None) => {
            normalized
                .raydium_clmm
                .as_mut()
                .ok_or_else(|| err("SOLANA_STATIC_WINDOW_IDENTITY"))?
                .tick_array_starts
                .clone_from(&original.tick_array_starts);
        }
        (None, Some(original)) => {
            normalized
                .orca_whirlpool
                .as_mut()
                .ok_or_else(|| err("SOLANA_STATIC_WINDOW_IDENTITY"))?
                .tick_array_starts
                .clone_from(&original.tick_array_starts);
        }
        _ => return Err(err("SOLANA_STATIC_WINDOW_PROTOCOL")),
    }
    if hash(original)? != hash(&normalized)? {
        return Err(err("SOLANA_STATIC_WINDOW_IDENTITY"));
    }
    Ok(())
}

impl Parser {
    /// Called under the normal chain actor after full native Bank assembly and
    /// independent finality. A pending plan cannot change the active catalog.
    pub(in crate::service) fn observe_static_windows(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        target: &Chain,
        catalog_identity: &str,
        source_id: &str,
        bank: &CommittedBank,
        finalized_witness: Option<&FinalizedBankWitness>,
    ) -> Result<BTreeSet<String>> {
        let mut blocked = BTreeSet::new();
        if cfg.finalized_witness_rpc_urls.is_empty() || !target.pools.iter().any(is_concentrated) {
            return Ok(blocked);
        }
        if finalized_witness.is_none_or(|witness| {
            !witness.matches_bank(
                bank.bank.slot,
                &bank.blockhash,
                bank.parent.bank.slot,
                &bank.parent.blockhash,
            ) || !cfg
                .finalized_witness_rpc_urls
                .iter()
                .any(|url| rpc::source_fingerprint(url) == witness.source_sha256)
        }) {
            return Err(err("STREAM_FINALIZED_WITNESS_REQUIRED"));
        }

        let runtime = self.load_runtime_catalog(chain, cfg)?;
        if runtime.catalog.identity()? != catalog_identity {
            return Err(err("STREAM_ADMITTED_CATALOG_CHANGED"));
        }
        let mut db = self.stores[&chain.key]
            .lock()
            .map_err(|_| err("STATE_LOCK_POISONED"))?;
        db.check_open_session(db.scope_session)?;
        let mut overlay =
            DiscoveryCatalog::load(&db, &runtime.operator_identity, &policy_identity(cfg)?)?;
        let mut dirty = false;
        for pool in target
            .pools
            .iter()
            .filter(|pool| is_concentrated(pool) && !runtime.discovered.contains_key(&pool.id))
        {
            if runtime
                .static_windows
                .get(&pool.id)
                .is_some_and(|slot| bank.bank.slot <= *slot)
            {
                blocked.insert(pool.id.clone());
                continue;
            }
            let account = native_pool_account(bank, &pool.id)?;
            let next = refreshed_static_pool(pool, &account)?;
            let prior = overlay.pending_windows.get(&pool.id);
            if let Some(next) = next {
                blocked.insert(pool.id.clone());
                let previous_sha256 = hash(pool)?;
                if let Some(prior) = prior {
                    if prior.observed_slot > bank.bank.slot
                        || (prior.source_id == source_id
                            && prior.previous_sha256 == previous_sha256
                            && hash(&prior.next)? == hash(&next)?)
                    {
                        continue;
                    }
                }
                overlay.pending_windows.insert(
                    pool.id.clone(),
                    PendingWindow {
                        source_id: source_id.into(),
                        observed_slot: bank.bank.slot,
                        previous_sha256,
                        next,
                    },
                );
                dirty = true;
            } else if prior.is_some_and(|prior| bank.bank.slot >= prior.observed_slot) {
                overlay.pending_windows.remove(&pool.id);
                dirty = true;
            }
        }
        if dirty {
            overlay.write(&mut db, WriteBatch::default())?;
        }
        Ok(blocked)
    }

    pub(super) async fn recover_static_window(
        &self,
        chain: &Chain,
        cfg: &YellowstoneConfig,
        after: &mut Option<String>,
    ) -> Result<bool> {
        let runtime = self.load_runtime_catalog(chain, cfg)?;
        let Some(id) = runtime
            .pending_windows
            .iter()
            .find(|id| after.as_ref().is_none_or(|last| *id > last))
            .or_else(|| runtime.pending_windows.first())
            .cloned()
        else {
            return Ok(false);
        };
        *after = Some(id.clone());
        let policy_identity = policy_identity(cfg)?;
        let (pending, owner_session) = {
            let db = self.stores[&chain.key]
                .lock()
                .map_err(|_| err("STATE_LOCK_POISONED"))?;
            let mut overlay =
                DiscoveryCatalog::load(&db, &runtime.operator_identity, &policy_identity)?;
            let Some(pending) = overlay.pending_windows.remove(&id) else {
                return Ok(false);
            };
            (pending, db.scope_session)
        };
        if runtime.discovered.contains_key(&id)
            || self.stream_status(&chain.key)?.source_id != pending.source_id
        {
            return Ok(false);
        }
        let primary = cfg.primary_source();
        let source = std::iter::once(&primary)
            .chain(&cfg.failover_sources)
            .find(|source| source.source_id == pending.source_id)
            .ok_or_else(|| err("SOLANA_DISCOVERY_SOURCE_CHANGED"))?;
        let template = runtime
            .catalog
            .pools
            .iter()
            .find(|pool| pool.id == id)
            .ok_or_else(|| err("SOLANA_STATIC_WINDOW_IDENTITY"))?;
        if hash(template)? != pending.previous_sha256 {
            return Ok(false);
        }
        validate_window_replacement(template, &pending.next)?;
        let target = self.scope_target(
            chain,
            &runtime.catalog.chain(chain),
            &runtime.tracked_pool_slots(),
        )?;
        let ProvenCandidate {
            qualified,
            manifest,
            manifest_bytes,
        } = self
            .qualify_candidate(
                chain,
                cfg,
                CandidateProbe {
                    catalog: &runtime.catalog,
                    source,
                    target: &target,
                    template,
                    pool: pending.next.clone(),
                    from_slot: pending.observed_slot,
                    explicit: true,
                    static_window: true,
                },
            )
            .await?;

        let _actor = self.chain_actors[&chain.key].lock().await;
        self.check_startup_open()?;
        let current = self.load_runtime_catalog(chain, cfg)?;
        if current.operator_identity != runtime.operator_identity
            || self.stream_status(&chain.key)?.source_id != pending.source_id
            || current
                .static_windows
                .get(&id)
                .is_some_and(|slot| *slot >= qualified.finalized.slot)
        {
            return Ok(true);
        }
        let mut effective = current.catalog;
        let active = effective
            .pools
            .iter_mut()
            .find(|pool| pool.id == id)
            .ok_or_else(|| err("SOLANA_STATIC_WINDOW_IDENTITY"))?;
        if hash(active)? != pending.previous_sha256 {
            return Ok(true);
        }
        validate_window_replacement(active, &qualified.pool)?;
        *active = qualified.pool.clone();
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
        // This records dependency planning on the local owner DB, including a
        // cold start without a quotable scope. Normal publication still needs
        // the live owner lease and a later independently verified Bank.
        db.check_open_session(owner_session)?;
        let mut overlay =
            DiscoveryCatalog::load(&db, &runtime.operator_identity, &policy_identity)?;
        let Some(active) = overlay.pending_windows.get(&id) else {
            return Ok(true);
        };
        if hash(active)? != hash(&pending)? {
            return Ok(true);
        }
        let evidence = DiscoveryEvidence::new(
            &qualified,
            runtime.catalog,
            &id,
            &manifest,
            runtime.operator_identity,
            manifest_bytes,
            runtime.discovered.into_keys().collect(),
            cfg,
            true,
            runtime.static_window_originals,
        )?;
        let slot = qualified.finalized.slot;
        overlay.pools.insert(id.clone(), qualified);
        overlay.pending_windows.remove(&id);
        overlay.persist(&mut db, &id, evidence, cfg)?;
        self.logger.event(
            "info",
            "solana_static_window_qualified",
            json!({
                "chain_key":chain.key, "pool_id":id, "bank_slot":slot,
            }),
        );
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    #[test]
    fn approved_clmm_pool_replaces_only_its_tick_array_window() {
        let fixture: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../integration/tools/reference/raydium-clmm/base-fixture.json",
        )))
        .unwrap();
        let approved: PoolConfig = serde_json::from_value(fixture["pool_config"].clone()).unwrap();
        let mut account = RpcAccount::decode(&fixture["rpc_accounts"][&approved.id]).unwrap();
        assert!(refreshed_static_pool(&approved, &account)
            .unwrap()
            .is_none());
        account.data[269..273].copy_from_slice(&240i32.to_le_bytes());
        let mut shifted = refreshed_static_pool(&approved, &account).unwrap().unwrap();
        assert_eq!(
            shifted.raydium_clmm.as_ref().unwrap().tick_array_starts,
            [60, 120, 180, 240, 300, 360, 420]
        );
        validate_window_replacement(&approved, &shifted).unwrap();
        assert!(refreshed_static_pool(&shifted, &account).unwrap().is_none());

        shifted.fee_numerator += 1;
        assert_eq!(
            validate_window_replacement(&approved, &shifted)
                .unwrap_err()
                .0,
            "SOLANA_STATIC_WINDOW_IDENTITY"
        );
    }
}
