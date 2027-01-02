use super::*;
use crate::{cache_gc::tests::direct_v2_fixture, evm_snapshot::CHAIN};
use futures_util::FutureExt;

#[tokio::test]
async fn exhausted_scope_waiters_do_not_join_the_compute_queue() {
    let (mut config, mut bank, out) = direct_v2_fixture();
    config.config.api.quote_concurrency = 1;
    config.config.api.quote_queue_capacity = 4;
    config.config.api.quote_queue_wait_ms = 2000;
    let index = bank.pools.iter().position(|pool| {
        out["sellToken"] == pool.token0 && out["buyToken"] == pool.token1
    }).unwrap();
    let missing = bank.pools.remove(index);
    bank.reference.scope_hash = xone_domain::scope_hash(&bank.pools).unwrap();
    let pair = missing.v2.as_ref().unwrap();
    config.config.chains.iter_mut().find(|c| c.key == CHAIN).unwrap().pools = vec![
        serde_json::from_value(json!({
            "id":missing.pool_id,"protocol":missing.protocol,
            "token0":missing.token0,"token1":missing.token1,
            "fee_numerator":missing.fee_numerator,"fee_denominator":missing.fee_denominator,
            "v2":{"expected_factory":pair.factory,"expected_code_sha256":pair.code_sha256},
            "program_id":"","accounts":[]
        })).unwrap(),
    ];
    let mut api = Api::new(config).unwrap();
    // Install just the catalog. Saturation must reject before any owner RPC.
    Arc::make_mut(&mut api.config).config.journal.state_control_sources
        .insert("unused".into(), "unused".into());
    api.scope_recovery = Arc::new(catalog(&api.config));
    api.replica.install_baseline(bank).unwrap();
    let _scope = api.scope_recovery[CHAIN].waiters.try_acquire().unwrap();
    let _compute = api.acquire_quote_capacity(CHAIN).unwrap();
    let error = api.quote_exact_out(serde_json::from_value(out).unwrap())
        .now_or_never().unwrap().unwrap_err();
    assert_eq!(error.0, "RATE_LIMITED");
    assert_eq!(api.metrics.quote_queue_waiting.load(Ordering::Relaxed), 0);
    assert_eq!(api.metrics.quote_global_capacity_rejected.load(Ordering::Relaxed), 0);
}
