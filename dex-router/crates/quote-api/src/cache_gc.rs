//! Periodic removal of expired/revoked cache owners releases old QuoteViews even
//! when the service receives no further quote or preparation requests.
use super::*;

/// The server's source-sync and cache workers must also stop if run() is
/// cancelled by an embedding application before graceful shutdown completes.
pub(crate) struct BackgroundTasks(pub(crate) Vec<tokio::task::JoinHandle<()>>);
impl BackgroundTasks {
    pub(crate) async fn stop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
        while let Some(task) = self.0.pop() {
            let _ = task.await;
        }
    }
}
impl Drop for BackgroundTasks {
    fn drop(&mut self) {
        for task in &self.0 {
            task.abort();
        }
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Pruned {
    pub exact_in: usize,
    pub exact_out: usize,
    pub preparations: usize,
}
impl Pruned {
    fn total(&self) -> usize {
        self.exact_in + self.exact_out + self.preparations
    }
}

trait Reclaim<T> {
    fn entries(&self) -> &BTreeMap<String, T>;
    fn retire(&mut self, id: &str) -> Option<T>;
}

impl<T> Reclaim<T> for BTreeMap<String, T> {
    fn entries(&self) -> &BTreeMap<String, T> {
        self
    }

    fn retire(&mut self, id: &str) -> Option<T> {
        self.remove(id)
    }
}

impl<T> Reclaim<T> for QuoteCache<T> {
    fn entries(&self) -> &BTreeMap<String, T> {
        self
    }

    fn retire(&mut self, id: &str) -> Option<T> {
        self.remove(id)
    }
}

fn reclaim<T>(cache: &Mutex<impl Reclaim<T>>, keep: impl Fn(&T) -> bool) -> Result<usize> {
    let mut entries = cache.lock().map_err(|_| err("CACHE_LOCK"))?;
    let expired: Vec<_> = entries
        .entries()
        .iter()
        .filter(|(_, value)| !keep(value))
        .map(|(key, _)| key.clone())
        .collect();
    let retired: Vec<_> = expired
        .iter()
        .filter_map(|key| entries.retire(key))
        .collect();
    drop(entries);
    let count = retired.len();
    // A final Arc may own a large snapshot; destroy it outside the cache lock.
    drop(retired);
    Ok(count)
}

pub(super) fn insert_quote<T>(
    mut cache: std::sync::MutexGuard<'_, QuoteCache<T>>,
    key: String,
    value: T,
    (global_capacity, chain_capacity): (usize, usize),
    chain: &str,
    refreshing: bool,
    metadata: impl Fn(&T) -> (&str, u64),
) -> Result<Option<T>> {
    // A retry can recompute the same economic commitment within one clock
    // tick. Its ID does not bind every observation or attached evidence.
    // Never replace a published entry or turn a rejected reuse into a hit.
    if cache.contains_key(&key) {
        drop(cache);
        return Err(err("QUOTE_EVIDENCE_CONFLICT"));
    }
    if cache.len() < chain_capacity {
        return Ok(cache.insert(key, value));
    }
    let mut chain_entries = 0;
    let mut oldest_chain = None;
    let mut oldest_global = None;
    for (id, entry) in cache.iter() {
        let (entry_chain, deadline) = metadata(entry);
        let candidate = (deadline, id);
        oldest_global = Some(oldest_global.map_or(candidate, |old| std::cmp::min(old, candidate)));
        if entry_chain == chain {
            chain_entries += 1;
            oldest_chain = Some(oldest_chain.map_or(candidate, |old| std::cmp::min(old, candidate)));
        }
    }
    let victim = if chain_entries >= chain_capacity {
        oldest_chain
    } else if cache.len() >= global_capacity {
        oldest_chain.or(oldest_global)
    } else {
        None
    };
    // Keep live evidence for the request being refreshed.
    if refreshing && victim.is_some_and(|(expires, id)| {
        expires > now_ms() && cache.same_request(&cache[id], &value)
    }) {
        return Err(err("QUOTE_CACHE_FULL"));
    }
    let victim = victim.map(|(_, id)| id.clone());
    let retired = victim.and_then(|id| cache.remove(&id));
    cache.insert(key, value);
    Ok(retired)
}

impl Api {
    pub(super) fn acquire_quote_view(&self, chain: &str) -> Result<Arc<QuoteView>> {
        match self.replica.quote_view(chain) {
            Err(error) if error.0 == "QUOTE_VIEW_BUDGET_EXHAUSTED" => {
                // A global limit can be held by a different chain's retired view.
                // Only remove expired or invalid owners, never live quote IDs.
                if self.prune_cached_views(now_ms())?.total() == 0 {
                    return Err(error);
                }
                self.replica.quote_view(chain)
            }
            result => result,
        }
    }

    pub(super) fn quote_cache_capacity(&self) -> (usize, usize) {
        let global = self.config.config.api.requests_per_minute.clamp(16, 10000) as usize;
        let chains = self.config.config.chains.len().max(1);
        (global, (global / chains).max(1))
    }
    pub(crate) fn prune_cached_views(&self, clock_ms: u64) -> Result<Pruned> {
        // Each request retains its own Arc, so removing a cache owner cannot
        // release a snapshot still held by an in-flight request.
        let exact_in = reclaim(&self.cache, |value| {
            value.expires > clock_ms && value.view.is_valid()
        })?;
        let exact_out = reclaim(&self.exact_out_cache, |value| {
            value.expires > clock_ms && value.view.is_valid()
        })?;
        let preparations = reclaim(&self.preparations, |value| {
            value.context.deadline_ms > clock_ms && value.view.is_valid()
        })?;
        Ok(Pruned {
            exact_in,
            exact_out,
            preparations,
        })
    }
    pub(crate) async fn maintain_cached_views(&self) {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            match self.prune_cached_views(now_ms()) {
                Ok(pruned) if pruned.total() != 0 => self.logger.event("info", "quote_cache_reclaimed", json!({
                    "exact_in":pruned.exact_in, "exact_out":pruned.exact_out, "preparations":pruned.preparations
                })),
                Err(error) => self.logger.event("error", "quote_cache_reclaim_failed", json!({"error_code":error.0})),
                _ => {}
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use num_bigint::BigUint;

    pub(crate) async fn populated() -> (Api, Snapshot, String, String) {
        populated_with_budget(QuoteViewBudget::default()).await
    }

    pub(crate) fn direct_v2_fixture() -> (ConfigSnapshot, Snapshot, Value) {
        let data: Value =
            serde_json::from_str(include_str!("../../../test/contracts/v2-exact-out.json"))
                .unwrap();
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
        snapshot.pools = serde_json::from_value(data["grid"]["pools"].clone()).unwrap();
        let clock = snapshot.pools[0]
            .v2
            .as_ref()
            .unwrap()
            .swap
            .as_ref()
            .unwrap();
        snapshot.reference.block.number_or_slot = clock.bank_block_number;
        snapshot.reference.block.hash = clock.bank_block_hash.clone();
        snapshot.reference.block.timestamp_ms = clock.bank_unix_timestamp * 1000;
        snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
        let mut adapters: Vec<_> = snapshot
            .pools
            .iter()
            .map(|p| p.adapter_version.clone())
            .collect();
        adapters.sort();
        adapters.dedup();
        snapshot.reference.adapter_set_hash = hash(&adapters).unwrap();
        let mut config = xone_config::load(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
            "dex-router",
        )
        .unwrap();
        config.config.routing.max_state_age_ms = 315_360_000_000;
        config.config.api.quote_timeout_ms = 10000;
        // Populate both real caches through the fixture's direct pool. Running
        // the multi-hop split optimizer in every concurrent GC test can spend
        // the entire quote TTL before the first cache entry is available.
        config.config.routing.max_hops = 1;
        config.config.routing.max_splits = 1;
        let request = json!({"chainKey":"evm:31337", "kind":"EXACT_OUT", "sellToken":data["grid"]["paths"][0][0],
            "buyToken":data["grid"]["paths"][0][1], "buyAmount":data["grid"]["target_output"],
            "maxSellAmount":data["grid"]["max_input"], "caller":data["context"]["sender"],
            "recipient":data["context"]["recipient"], "slippageBps":50, "verification":"FAST"});
        (config, snapshot, request)
    }

    async fn populated_with_budget(budget: QuoteViewBudget) -> (Api, Snapshot, String, String) {
        let (config, snapshot, request) = direct_v2_fixture();
        let api = Api::with_quote_view_budget(config, budget).unwrap();
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let exact_out = api
            .quote_exact_out(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        let mut request = request;
        request["kind"] = "EXACT_IN".into();
        request["sellAmount"] = exact_out["requiredSellAmount"].clone();
        request.as_object_mut().unwrap().remove("buyAmount");
        request.as_object_mut().unwrap().remove("maxSellAmount");
        let exact_in = api
            .quote(serde_json::from_value(request).unwrap())
            .await
            .unwrap();
        let cached = api.cache.lock().unwrap().values().next().unwrap().clone();
        solana_simulation::store(
            &api,
            cached.view,
            cached.plan.context,
            snapshot.pools[0].clone(),
            Vec::new(),
            &json!({"ready":true,"preparationHash":"prepared","quoteId":exact_in["quoteId"]}),
            Some(
                xone_execution_preparation::AccountSnapshot {
                    schema_version: 1,
                    chain_key: "solana:fixture".into(),
                    genesis_hash: "fixture".into(),
                    observed_slot: 1,
                    accounts: BTreeMap::new(),
                }
                .freeze()
                .unwrap(),
            ),
        )
        .unwrap();
        (
            api,
            snapshot,
            exact_in["quoteId"].as_str().unwrap().into(),
            exact_out["quoteId"].as_str().unwrap().into(),
        )
    }

    #[tokio::test]
    async fn quote_view_budget_reclaims_revoked_owners_before_retrying_http_quotes() {
        let (api, mut snapshot, exact_in, _) = populated_with_budget(QuoteViewBudget {
            per_chain_views: 1,
            ..Default::default()
        })
        .await;
        let chain = "evm:31337";
        let mut headers = HeaderMap::new();
        if !api.config.token.is_empty() {
            headers.insert(
                "authorization",
                format!("Bearer {}", api.config.token).parse().unwrap(),
            );
        }
        let pool = &snapshot.pools[0];
        let mut request = json!({"chainKey":chain,"kind":"EXACT_IN","sellToken":pool.token0,
            "buyToken":pool.token1,"sellAmount":"1000","slippageBps":50,"verification":"FAST"});
        let in_flight = api.cache.lock().unwrap()[&exact_in].view.clone();
        snapshot.reference.online_generation += 1;
        snapshot.reference.journal_seq += 1;
        api.replica.install_baseline(snapshot.clone()).unwrap();
        for kind in ["EXACT_IN", "EXACT_OUT"] {
            let state = State(api.clone());
            let result = if kind == "EXACT_IN" {
                quote(state, headers.clone(), request.to_string().into()).await
            } else {
                request["kind"] = kind.into();
                request.as_object_mut().unwrap().remove("sellAmount");
                request["buyAmount"] = "1000".into();
                request["maxSellAmount"] = "10000".into();
                exact_out::quote(state, headers.clone(), request.to_string().into()).await
            };
            let error = result.unwrap_err();
            assert_eq!(error.status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error.body["error"], "QUOTE_VIEW_BUDGET_EXHAUSTED");
        }
        assert!(api.cache.lock().unwrap().is_empty());
        assert!(api.exact_out_cache.lock().unwrap().is_empty());
        assert!(api.preparations.lock().unwrap().is_empty());
        let stats = api.replica.quote_view_stats(chain).unwrap();
        assert_eq!(stats.chain_views, 1);
        assert!(stats.chain_bytes > 0 && stats.chain_rejected >= 2);
        let metrics = api.recovery_prometheus();
        for (metric, value) in [
            ("versions", stats.chain_views),
            ("estimated_bytes", stats.chain_bytes),
            ("rejected_total", stats.chain_rejected),
        ] {
            assert!(metrics.contains(&format!(
                "xone_quote_view_{metric}{{chain={chain:?}}} {value}\n"
            )));
        }
        drop(in_flight);
        let head = api.acquire_quote_view(chain).unwrap();
        assert_eq!(head.reference, snapshot.reference);
    }

    #[tokio::test]
    async fn quote_view_budget_retries_when_only_revoked_cache_entries_hold_the_slot() {
        let (api, mut snapshot, _, _) = populated_with_budget(QuoteViewBudget {
            per_chain_views: 1,
            ..Default::default()
        })
        .await;
        snapshot.reference.online_generation += 1;
        snapshot.reference.journal_seq += 1;
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let head = api.acquire_quote_view("evm:31337").unwrap();
        assert_eq!(head.reference, snapshot.reference);
        let stats = api.replica.quote_view_stats("evm:31337").unwrap();
        assert_eq!(stats.chain_rejected, 1);
    }

    #[tokio::test]
    async fn reorg_round_trip_a_to_b_to_a_never_reuses_an_old_epoch_quote() {
        let (config, a, mut request) = direct_v2_fixture();
        let api = Api::new(config).unwrap();
        api.replica.install_baseline(a.clone()).unwrap();
        request["kind"] = "EXACT_IN".into();
        request["sellAmount"] = "1000".into();
        request.as_object_mut().unwrap().remove("buyAmount");
        request.as_object_mut().unwrap().remove("maxSellAmount");
        let parsed = serde_json::from_value(request.clone()).unwrap();
        let quote_a = api.quote(parsed).await.unwrap();

        let swap_a = a.pools[3].v2.as_ref().unwrap().swap.as_ref().unwrap();
        let input = BigUint::from(1000u32);
        let fee_input: BigUint = input * BigUint::from(997u32);
        let expected_a: BigUint = fee_input.clone() * swap_a.raw_balance1.0.clone()
            / (swap_a.raw_balance0.0.clone() * BigUint::from(1000u32) + &fee_input);
        assert_eq!(quote_a["grossBuyAmount"], expected_a.to_string());

        let mut b = a.clone();
        b.reference.canonical_epoch += 1;
        b.reference.journal_seq += 2;
        b.reference.block.hash =
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb".into();
        for (index, pool) in b.pools.iter_mut().enumerate() {
            let swap = pool.v2.as_mut().unwrap().swap.as_mut().unwrap();
            if index == 0 || index == 3 {
                swap.raw_balance0 = "2000000000000000000000000".parse().unwrap();
            }
            swap.bank_block_number = b.reference.block.number_or_slot;
            swap.bank_block_hash = b.reference.block.hash.clone();
            swap.bank_unix_timestamp = b.reference.block.timestamp_ms / 1000;
            let (reserve0, reserve1) = (swap.raw_balance0.clone(), swap.raw_balance1.clone());
            let _ = swap;
            if index == 0 || index == 3 {
                pool.reserve0 = reserve0;
                pool.reserve1 = reserve1;
            }
        }
        b.reference.scope_hash = xone_domain::scope_hash(&b.pools).unwrap();
        let mut begin_b = a.clone();
        begin_b.reference.canonical_epoch += 1;
        begin_b.reference.journal_seq += 1;
        let old_a = api.replica.view("evm:31337").unwrap();
        api.replica
            .apply(Record {
                kind: "REORG_BEGIN".into(),
                record_id: hash(&begin_b.reference).unwrap(),
                payload_hash: hash(&begin_b.pools).unwrap(),
                reference: begin_b.reference,
                pools: begin_b.pools,
                normalized_facts: None,
            })
            .unwrap();
        assert!(!old_a.is_valid());
        api.replica
            .apply(Record {
                kind: "REORG_COMMIT".into(),
                record_id: hash(&b.reference).unwrap(),
                payload_hash: hash(&b.pools).unwrap(),
                reference: b.reference.clone(),
                pools: b.pools.clone(),
                normalized_facts: None,
            })
            .unwrap();
        let quote_b = api
            .quote(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        let swap_b = b.pools[3].v2.as_ref().unwrap().swap.as_ref().unwrap();
        let expected_b: BigUint = fee_input.clone() * swap_b.raw_balance1.0.clone()
            / (swap_b.raw_balance0.0.clone() * BigUint::from(1000u32) + &fee_input);
        assert_eq!(quote_b["grossBuyAmount"], expected_b.to_string());
        assert_ne!(quote_b["grossBuyAmount"], quote_a["grossBuyAmount"]);

        let mut returned = a;
        returned.reference.canonical_epoch += 2;
        returned.reference.journal_seq += 4;
        let mut begin_a = b.clone();
        begin_a.reference.canonical_epoch += 1;
        begin_a.reference.journal_seq += 1;
        let old_b = api.replica.view("evm:31337").unwrap();
        api.replica
            .apply(Record {
                kind: "REORG_BEGIN".into(),
                record_id: hash(&begin_a.reference).unwrap(),
                payload_hash: hash(&begin_a.pools).unwrap(),
                reference: begin_a.reference,
                pools: begin_a.pools,
                normalized_facts: None,
            })
            .unwrap();
        assert!(!old_b.is_valid());
        api.replica
            .apply(Record {
                kind: "REORG_COMMIT".into(),
                record_id: hash(&returned.reference).unwrap(),
                payload_hash: hash(&returned.pools).unwrap(),
                reference: returned.reference.clone(),
                pools: returned.pools.clone(),
                normalized_facts: None,
            })
            .unwrap();
        let quote_a_again = api
            .quote(serde_json::from_value(request).unwrap())
            .await
            .unwrap();
        assert_eq!(quote_a_again["grossBuyAmount"], quote_a["grossBuyAmount"]);
        assert_ne!(quote_a_again["quoteId"], quote_a["quoteId"]);
        assert_eq!(
            quote_a_again["snapshotRef"]["block"]["hash"],
            quote_a["snapshotRef"]["block"]["hash"]
        );
        assert_eq!(quote_a_again["snapshotRef"]["canonical_epoch"], 3);
        assert_eq!(quote_a_again["snapshotRef"]["journal_seq"], 5);
    }

    #[tokio::test]
    async fn request_index_tracks_replacements_eviction_and_reclamation() {
        let (api, _, id, _) = populated().await;
        let template = api.cache.lock().unwrap()[&id].clone();
        let view = &template.view;
        let hashes = ["a", "aa", "b"];
        let blocked = Arc::new(Value::Null);
        let mut seed = 17u32;
        let mut evicted = 0;
        let mut reclaimed = 0;
        api.cache.lock().unwrap().clear();
        for _ in 0..512 {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            let id = ((seed >> 8) % 32).to_string();
            let mut entry = template.clone();
            entry.request_hash = hashes[(seed >> 16) as usize % hashes.len()].into();
            entry.expires = u64::from(seed >> 28);
            if seed & 0x80 != 0 {
                entry.response = blocked.clone();
            }
            {
                let mut cache = api.cache.lock().unwrap();
                match seed % 16 {
                    0 => {
                        drop(cache);
                        reclaimed += reclaim(&api.cache, |c| c.expires > 3).unwrap();
                    }
                    1..=3 => { cache.remove(&id); }
                    4..=6 => { cache.insert(id, entry); }
                    _ if !cache.contains_key(&id) => {
                        let retired = insert_quote(
                            cache, id, entry, (12, 10), &view.reference.block.chain_key, false,
                            |c| (&c.view.reference.block.chain_key, c.expires),
                        ).unwrap();
                        evicted += usize::from(retired.is_some());
                    }
                    _ => {}
                }
            }
            let cache = api.cache.lock().unwrap();
            cache.assert_index();
            for hash in hashes {
                let expected = cache.iter().filter(|(_, c)| {
                    c.request_hash == hash && c.view.source == view.source && c.expires > 7
                        && c.view.is_valid() && state_policy::can_reuse_quote(&c.response)
                }).min_by_key(|(id, c)| (std::cmp::Reverse(c.expires), *id));
                let found = cache.lookup(hash, view, 7);
                assert_eq!(found.as_ref().map(|(hit, _)| &hit.0), expected.map(|(id, _)| id));
            }
        }
        assert!(evicted > 0 && reclaimed > 0);
        let mut cache = api.cache.lock().unwrap();
        cache.clear();
        cache.assert_index();
    }

    #[test]
    fn reclaimed_values_are_destroyed_after_cache_lock_is_released() {
        struct Probe {
            cache: std::sync::Weak<Mutex<BTreeMap<String, Probe>>>,
            dropped: Arc<AtomicBool>,
        }
        impl Drop for Probe {
            fn drop(&mut self) {
                if let Some(cache) = self.cache.upgrade() {
                    assert!(
                        cache.try_lock().is_ok(),
                        "Reclaimed value destroyed under cache lock"
                    );
                    self.dropped.store(true, Ordering::Release);
                }
            }
        }
        let cache = Arc::new(Mutex::new(BTreeMap::new()));
        let dropped = Arc::new(AtomicBool::new(false));
        cache.lock().unwrap().insert(
            "expired".into(),
            Probe {
                cache: Arc::downgrade(&cache),
                dropped: dropped.clone(),
            },
        );
        assert_eq!(reclaim(&cache, |_| false).unwrap(), 1);
        assert!(dropped.load(Ordering::Acquire));
        assert!(cache.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn expiry_boundary_prunes_all_three_caches_and_retains_live_entries() {
        let (api, _, exact_in, exact_out) = populated().await;
        {
            let mut cache = api.cache.lock().unwrap();
            cache.get_mut(&exact_in).unwrap().expires = 101;
            let mut expired = cache[&exact_in].clone();
            expired.expires = 100;
            cache.insert("expired".into(), expired);
        }
        {
            let mut cache = api.exact_out_cache.lock().unwrap();
            cache.get_mut(&exact_out).unwrap().expires = 101;
            let mut expired = cache[&exact_out].clone();
            expired.expires = 100;
            cache.insert("expired".into(), expired);
        }
        {
            let mut cache = api.preparations.lock().unwrap();
            cache.get_mut("prepared").unwrap().context.deadline_ms = 101;
            let mut expired = cache["prepared"].clone();
            expired.context.deadline_ms = 100;
            cache.insert("expired".into(), expired);
        }
        assert_eq!(
            api.prune_cached_views(100).unwrap(),
            Pruned {
                exact_in: 1,
                exact_out: 1,
                preparations: 1
            }
        );
        assert!(api.cache.lock().unwrap().contains_key(&exact_in));
        assert!(api.exact_out_cache.lock().unwrap().contains_key(&exact_out));
        assert!(api.preparations.lock().unwrap().contains_key("prepared"));
        assert_eq!(api.prune_cached_views(100).unwrap(), Pruned::default());
        assert_eq!(
            api.prune_cached_views(101).unwrap(),
            Pruned {
                exact_in: 1,
                exact_out: 1,
                preparations: 1
            }
        );
    }

    #[tokio::test]
    async fn revocation_reclaims_cached_view_and_account_capture_without_more_requests() {
        let (api, mut snapshot, _, _) = populated().await;
        let view = api.replica.view("evm:31337").unwrap();
        let weak_view = Arc::downgrade(&view);
        let weak_capture = Arc::downgrade(
            api.preparations.lock().unwrap()["prepared"]
                .accounts
                .as_ref()
                .unwrap(),
        );
        snapshot.reference.online_generation += 1;
        snapshot.reference.journal_seq += 1;
        api.replica.install_baseline(snapshot).unwrap();
        assert!(!view.is_valid());
        drop(view);
        assert!(weak_view.upgrade().is_some());
        assert!(weak_capture.upgrade().is_some());
        assert_eq!(
            api.prune_cached_views(0).unwrap(),
            Pruned {
                exact_in: 1,
                exact_out: 1,
                preparations: 1
            }
        );
        assert!(weak_view.upgrade().is_none());
        assert!(weak_capture.upgrade().is_none());
        assert!(api.replica.view("evm:31337").unwrap().is_valid());
    }

    #[tokio::test]
    async fn in_flight_handle_survives_cache_reclamation_until_request_drops_it() {
        let (api, mut snapshot, exact_in, _) = populated().await;
        let in_flight = api.cache.lock().unwrap()[&exact_in].clone();
        let weak = Arc::downgrade(&in_flight.view);
        snapshot.reference.online_generation += 1;
        snapshot.reference.journal_seq += 1;
        api.replica.install_baseline(snapshot).unwrap();
        api.prune_cached_views(u64::MAX).unwrap();
        assert!(weak.upgrade().is_some());
        assert_eq!(in_flight.response["quoteId"], exact_in);
        assert!(!in_flight.view.is_valid());
        drop(in_flight);
        assert!(weak.upgrade().is_none());
    }
}

#[cfg(test)]
mod task_tests {
    use super::*;
    #[tokio::test]
    async fn maintenance_runs_without_quote_traffic_and_can_be_cancelled() {
        let (api, _, exact_in, exact_out) = super::tests::populated().await;
        api.cache
            .lock()
            .unwrap()
            .get_mut(&exact_in)
            .unwrap()
            .expires = 0;
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&exact_out)
            .unwrap()
            .expires = 0;
        api.preparations
            .lock()
            .unwrap()
            .get_mut("prepared")
            .unwrap()
            .context
            .deadline_ms = 0;
        let maintenance = api.clone();
        let task = tokio::spawn(async move { maintenance.maintain_cached_views().await });
        let reclaimed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let empty = api.cache.lock().unwrap().is_empty()
                    && api.exact_out_cache.lock().unwrap().is_empty()
                    && api.preparations.lock().unwrap().is_empty();
                if empty {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        reclaimed.expect("Idle maintenance did not reclaim expired cache entries");
        assert_eq!(api.prune_cached_views(u64::MAX).unwrap(), Pruned::default());
    }
    #[tokio::test]
    async fn dropping_server_task_guard_aborts_its_workers() {
        let (started, ready) = tokio::sync::oneshot::channel();
        let (released, done) = tokio::sync::oneshot::channel();
        struct Released(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for Released {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let task = tokio::spawn(async move {
            let _released = Released(Some(released));
            let _ = started.send(());
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        let workers = BackgroundTasks(vec![task]);
        drop(workers);
        tokio::time::timeout(Duration::from_secs(1), done)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn normal_http_service_reclaims_idle_caches_and_stops_maintenance_on_shutdown() {
        let (mut api, snapshot, exact_in, exact_out) = super::tests::populated().await;
        let source_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source_url = format!("http://{}", source_listener.local_addr().unwrap());
        let source_router = Router::new().route(
            "/internal/chains/{chain}/baseline",
            get({
                let snapshot = snapshot.clone();
                move || {
                    let snapshot = snapshot.clone();
                    async move { Json(snapshot) }
                }
            }),
        );
        let source_task = tokio::spawn(async move {
            axum::serve(source_listener, source_router).await.unwrap();
        });
        let mut source_guard = BackgroundTasks(vec![source_task]);
        let config = Arc::make_mut(&mut api.config);
        config.config.journal.source_urls = vec![source_url];
        config
            .config
            .chains
            .retain(|chain| chain.key == "evm:31337");
        let mut retained = api.cache.lock().unwrap()[&exact_in].clone();
        retained.expires = 0;
        api.cache
            .lock()
            .unwrap()
            .get_mut(&exact_in)
            .unwrap()
            .expires = 0;
        api.exact_out_cache
            .lock()
            .unwrap()
            .get_mut(&exact_out)
            .unwrap()
            .expires = 0;
        api.preparations
            .lock()
            .unwrap()
            .get_mut("prepared")
            .unwrap()
            .context
            .deadline_ms = 0;
        let capture = Arc::downgrade(
            api.preparations.lock().unwrap()["prepared"]
                .accounts
                .as_ref()
                .unwrap(),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(api.clone(), listener, async move {
            let _ = stopped.await;
        }));
        let health = reqwest::Client::new()
            .get(format!("{url}/health/live"))
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let empty = api.cache.lock().unwrap().is_empty()
                    && api.exact_out_cache.lock().unwrap().is_empty()
                    && api.preparations.lock().unwrap().is_empty();
                if empty {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Normal service did not reclaim idle caches");
        assert!(capture.upgrade().is_none());
        assert!(api.replica.view("evm:31337").unwrap().is_valid());
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(3), server)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        api.cache
            .lock()
            .unwrap()
            .insert("after-shutdown".into(), retained);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert!(api.cache.lock().unwrap().contains_key("after-shutdown"));
        source_guard.stop().await;
    }
}
