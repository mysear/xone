use super::{now_ms, Api, QuoteView};
use serde_json::{json, Value};
use std::{collections::BTreeMap, fmt::Write, sync::Mutex};
use xone_domain::SnapshotRef;

pub(super) struct AppliedBaseline {
    installed: SnapshotRef,
    source: &'static str,
    timestamp_ms: u64,
    bytes: u64,
}

impl AppliedBaseline {
    fn covers(&self, current: &SnapshotRef) -> bool {
        let base = &self.installed;
        // A normal child can change writer epoch without replacing the baseline.
        base.block.chain_key == current.block.chain_key
            && base.online_generation == current.online_generation
            && base.canonical_epoch == current.canonical_epoch
            && base.scope_hash == current.scope_hash
            && base.adapter_set_hash == current.adapter_set_hash
            && base.owner_service == current.owner_service
            && base.owner_assignment_version == current.owner_assignment_version
            && base.schema_version == current.schema_version
            && (base.journal_seq < current.journal_seq || base == current)
    }
}

#[derive(Clone, Default)]
pub(crate) struct ScopeRecoveryTiming {
    first_snapshot_ms: Option<u64>,
    first_target_ms: Option<u64>,
    first_quote_ms: Option<u64>,
    first_quote_generation: Option<u64>,
    first_verified_quote_ms: Option<u64>,
    first_verified_quote_generation: Option<u64>,
    latest_generation: u64,
    latest_seq: u64,
    checked_graph_version: Option<u64>,
    last_qualified_pools: usize,
}
pub(crate) type RecoveryTimings = Mutex<BTreeMap<String, ScopeRecoveryTiming>>;
impl Api {
    pub(super) fn record_baseline(
        &self,
        installed: &SnapshotRef,
        source: &'static str,
        timestamp_ms: u64,
        bytes: u64,
    ) {
        if let Some(sync) = self.chain_sync.get(&installed.block.chain_key) {
            if let Ok(mut current) = sync.baseline.lock() {
                *current = Some(AppliedBaseline {
                    installed: installed.clone(),
                    source,
                    timestamp_ms,
                    bytes,
                });
            }
        }
    }

    fn baseline_metrics(&self, view: &QuoteView, now: u64) -> Option<(&'static str, u64, u64)> {
        let sync = self.chain_sync.get(&view.reference.block.chain_key)?;
        let current = sync.baseline.lock().ok()?;
        let base = current.as_ref()?;
        (view.is_valid() && base.covers(&view.reference)).then(|| {
            (base.source, now.saturating_sub(base.timestamp_ms), base.bytes)
        })
    }

    fn recovery_elapsed_ms(&self) -> u64 {
        self.constructed_at
            .elapsed()
            .as_millis()
            .min(u64::MAX as u128) as u64
    }
    pub(crate) fn observe_qualified_view(&self, view: &QuoteView) {
        let eligible = view.graph.active_pool_count();
        if eligible == 0 {
            return;
        }
        let chain = &view.reference.block.chain_key;
        let elapsed = self.recovery_elapsed_ms();
        {
            let Ok(mut all) = self.metrics.recovery.lock() else {
                return;
            };
            let timing = all.entry(chain.clone()).or_default();
            let generation = view.reference.online_generation;
            let seq = view.reference.journal_seq;
            if timing.first_snapshot_ms.is_some()
                && (generation, seq) <= (timing.latest_generation, timing.latest_seq)
            {
                return;
            }
            timing.first_snapshot_ms.get_or_insert(elapsed);
            timing.latest_generation = generation;
            timing.latest_seq = seq;
            timing.last_qualified_pools = eligible;
            // Graph::update preserves this version across state-only blocks.
            // Check the configured IDs once per topology until first coverage.
            if timing.first_target_ms.is_some()
                || timing.checked_graph_version == Some(view.graph_version)
            {
                return;
            }
            timing.checked_graph_version = Some(view.graph_version);
        }
        // A large target must not block quotes or observations on other chains.
        let Some(configured) = self.config.config.chains.iter().find(|c| c.key == *chain) else {
            return;
        };
        if configured.pools.is_empty()
            || configured.pools.len() > eligible
            || !configured
                .pools
                .iter()
                .all(|p| view.graph.has_pool_edges(&p.id))
        {
            return;
        }
        if let Ok(mut all) = self.metrics.recovery.lock() {
            if let Some(timing) = all.get_mut(chain) {
                timing.first_target_ms =
                    Some(timing.first_target_ms.map_or(elapsed, |ms| ms.min(elapsed)));
            }
        }
    }
    pub(crate) fn observe_successful_quote(&self, view: &QuoteView, response: &Value) {
        if let Ok(mut all) = self.metrics.recovery.lock() {
            if let Some(timing) = all.get_mut(&view.reference.block.chain_key) {
                let elapsed = self.recovery_elapsed_ms();
                let generation = view.reference.online_generation;
                if timing.first_quote_ms.is_none() {
                    timing.first_quote_ms = Some(elapsed);
                    timing.first_quote_generation = Some(generation);
                }
                if timing.first_verified_quote_ms.is_none()
                    && response["verification"]["level"] == "VERIFIED"
                    && response["verification"]["success"] == true
                {
                    timing.first_verified_quote_ms = Some(elapsed);
                    timing.first_verified_quote_generation = Some(generation);
                }
            }
        }
    }
    pub(crate) fn observe_ready_view(&self, chain: &str) {
        if let Ok(view) = self.replica.view(chain) {
            let _ = self.check_view(&view);
        }
    }
    pub(crate) fn recovery_status(&self, chain: &str, ready: Option<&QuoteView>) -> Value {
        let mut status = self
            .metrics
            .recovery
            .lock()
            .ok()
            .and_then(|all| all.get(chain).cloned())
            .map_or_else(
                || json!({"observed":false}),
                |timing| {
                    json!({
                        "observed":true,
                        "first_qualified_snapshot_ms":timing.first_snapshot_ms,
                        "startup_to_target_scope_ready_ms":timing.first_target_ms,
                        "first_successful_quote_ms":timing.first_quote_ms,
                        "first_quote_generation":timing.first_quote_generation,
                        "first_verified_quote_ms":timing.first_verified_quote_ms,
                        "first_verified_quote_generation":timing.first_verified_quote_generation,
                        "online_generation":timing.latest_generation,
                        "last_qualified_pool_count":timing.last_qualified_pools,
                        "history_blocks_readiness":false,
                        "timing_origin":"quote_api_created",
                    })
                },
            );
        if let Some(configured) = self.config.config.chains.iter().find(|c| c.key == chain) {
            status["configured_scope_pool_count"] = configured.pools.len().into();
        }
        status["active_scope_pool_count"] = ready.map_or(0, |v| v.graph.active_pool_count()).into();
        if let Some(view) = ready {
            let now = now_ms();
            status["online_state_age_ms"] = now
                .saturating_sub(view.reference.block.timestamp_ms)
                .into();
            if let Some((source, age, bytes)) = self.baseline_metrics(view, now) {
                status["baseline_source"] = source.into();
                status["baseline_age_ms"] = age.into();
                status["bounded_tail_bytes"] = bytes.into();
            }
        }
        status
    }
    pub(crate) fn recovery_prometheus(&self) -> String {
        let mut result = String::new();
        // Only use the local replica. check_view records milestones and takes
        // the recovery lock, so do not hold it while qualifying a view.
        for configured in &self.config.config.chains {
            let chain = &configured.key;
            let ready = self
                .replica
                .view(chain)
                .ok()
                .filter(|v| self.check_view(v).is_ok());
            let _ = writeln!(
                result,
                "xone_configured_scope_pool_count{{chain={chain:?}}} {}\n\
                 xone_active_scope_pool_count{{chain={chain:?}}} {}",
                configured.pools.len(),
                ready.as_ref().map_or(0, |v| v.graph.active_pool_count())
            );
            if let Some(view) = ready {
                let now = now_ms();
                let age = now.saturating_sub(view.reference.block.timestamp_ms);
                if let Some((source, baseline_age, bytes)) = self.baseline_metrics(&view, now) {
                    let _ = writeln!(
                        result,
                        "xone_baseline_source_info{{chain={chain:?},source={source:?}}} 1\n\
                         xone_baseline_age_seconds{{chain={chain:?}}} {:.3}\n\
                         xone_bounded_tail_bytes{{chain={chain:?}}} {bytes}",
                        baseline_age as f64 / 1000.0
                    );
                }
                let _ = writeln!(
                    result,
                    "xone_online_generation{{chain={chain:?}}} {}\n\
                     xone_online_state_age_seconds{{chain={chain:?}}} {:.3}",
                    view.reference.online_generation,
                    age as f64 / 1000.0
                );
            }
        }
        if let Ok(by_chain) = self.replica.quote_view_stats_by_chain() {
            for configured in &self.config.config.chains {
                let chain = &configured.key;
                let Some(stats) = by_chain.get(chain) else {
                    continue;
                };
                let _ = writeln!(
                    result,
                    "xone_quote_view_versions{{chain={chain:?}}} {}\n\
                     xone_quote_view_estimated_bytes{{chain={chain:?}}} {}\n\
                     xone_quote_view_rejected_total{{chain={chain:?}}} {}",
                    stats.chain_views, stats.chain_bytes, stats.chain_rejected,
                );
            }
        }
        if let Ok(all) = self.metrics.recovery.lock() {
            for (chain, timing) in all.iter() {
                if let Some(ms) = timing.first_target_ms {
                    let _ = writeln!(
                        result,
                        "xone_startup_to_target_scope_ready_seconds{{chain={chain:?}}} {:.3}",
                        ms as f64 / 1000.0
                    );
                }
                if let Some(ms) = timing.first_snapshot_ms {
                    let _ = writeln!(
                        result,
                        "xone_first_qualified_snapshot_seconds{{chain={chain:?}}} {:.3}",
                        ms as f64 / 1000.0
                    );
                }
                if let Some(ms) = timing.first_quote_ms {
                    let _ = writeln!(
                        result,
                        "xone_first_successful_quote_seconds{{chain={chain:?}}} {:.3}",
                        ms as f64 / 1000.0
                    );
                }
                if let Some(ms) = timing.first_verified_quote_ms {
                    let _ = writeln!(
                        result,
                        "xone_startup_to_first_verified_quote_seconds{{chain={chain:?}}} {:.3}",
                        ms as f64 / 1000.0
                    );
                }
                let _ = writeln!(
                    result,
                    "xone_last_qualified_scope_pool_count{{chain={chain:?}}} {}",
                    timing.last_qualified_pools
                );
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evm_snapshot::{snapshot, CHAIN};
    use xone_domain::{scope_hash, Amount};

    #[tokio::test]
    async fn target_requires_searchable_ids_and_outlasts_scope_suspension() {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        let target = snapshot(3);
        let pool = &target.pools[0];
        cfg.config
            .chains
            .iter_mut()
            .find(|c| c.key == CHAIN)
            .unwrap()
            .pools =
            vec![
                serde_json::from_value(json!({"id":pool.pool_id,"protocol":pool.protocol,
                "token0":pool.token0,"token1":pool.token1,"fee_numerator":3,"fee_denominator":1000,
                "program_id":"","accounts":[]}))
                .unwrap(),
            ];
        let api = Api::new(cfg).unwrap();
        let mut other = snapshot(1);
        other.pools[0].pool_id = format!("0x{:040x}", 4);
        other.reference.scope_hash = scope_hash(&other.pools).unwrap();
        let mut excluded = snapshot(2);
        excluded.pools[0].reserve0 = Amount::zero();
        excluded.pools.push(other.pools[0].clone());
        excluded.reference.scope_hash = scope_hash(&excluded.pools).unwrap();
        for baseline in [other, excluded] {
            api.replica.install_baseline(baseline).unwrap();
            api.observe_ready_view(CHAIN);
            let view = api.replica.view(CHAIN).unwrap();
            let status = api.recovery_status(CHAIN, Some(&view));
            assert_eq!(status["active_scope_pool_count"], 1);
            assert_eq!(status["configured_scope_pool_count"], 1);
            assert!(status["startup_to_target_scope_ready_ms"].is_null());
        }
        let old = api.replica.view(CHAIN).unwrap();
        api.replica.install_baseline(target).unwrap();
        api.observe_ready_view(CHAIN);
        api.observe_qualified_view(&old);
        let view = api.replica.view(CHAIN).unwrap();
        let status = api.recovery_status(CHAIN, Some(&view));
        assert_eq!(status["online_generation"], 3);
        assert!(status["startup_to_target_scope_ready_ms"].is_u64());
        assert!(status["online_state_age_ms"].is_u64());
        let metric = format!("xone_startup_to_target_scope_ready_seconds{{chain={CHAIN:?}}}");
        let before = api.recovery_prometheus();
        assert!(before.contains(&metric));
        api.replica.suspend(CHAIN);
        let after = api.recovery_prometheus();
        assert!(after.contains(&metric));
        assert!(after.contains(&format!(
            "xone_active_scope_pool_count{{chain={CHAIN:?}}} 0\n"
        )));
        assert!(!after.contains(&format!("xone_online_generation{{chain={CHAIN:?}}}")));
        assert!(!after.contains(&format!("xone_online_state_age_seconds{{chain={CHAIN:?}}}")));
    }
}
