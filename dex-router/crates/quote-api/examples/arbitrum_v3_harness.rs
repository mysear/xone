//! Loopback HTTP and the real worker for integration/tools/acceptance/arbitrum_v3.cjs.
use std::fs;
use xone_domain::{hash, scope_hash, Pool, Snapshot};
use xone_simulation::{evm_fixture::ARBITRUM_V3_SIMULATOR_VERSION, worker::LocalSimulationBundle};

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1).expect("fixture directory");
    if arg == "--evm-simulation-worker" {
        if let Err(error) = xone_simulation::worker::run_stdio() {
            eprintln!("{}", error.0);
            std::process::exit(1);
        }
        return;
    }
    let dir = std::path::Path::new(&arg);
    let config = xone_config::load(&dir.join("config-test.yaml"), "dex-router").unwrap();
    assert!(config.config.simulation.arbitrum_fee_rpc_url.as_deref()
        .is_some_and(|url| url.starts_with("http://127.0.0.1:")));
    let bundle: LocalSimulationBundle =
        serde_json::from_slice(&fs::read(dir.join("bundle.json")).unwrap()).unwrap();
    let mut pools: Vec<Pool> =
        serde_json::from_slice(&fs::read(dir.join("pools.json")).unwrap()).unwrap();
    pools.sort_by_key(|pool| pool.fee_numerator);
    assert_eq!(pools.len(), 2);
    assert_eq!([pools[0].fee_numerator, pools[1].fee_numerator], [500, 3000]);
    assert_eq!(pools[0].adapter_version, pools[1].adapter_version);
    assert_ne!(pools[0].pool_id, pools[1].pool_id);
    if let Some(tier) = std::env::args().nth(2) {
        let fee = tier.parse::<u64>().expect("single-pool fee tier");
        pools.retain(|pool| pool.fee_numerator == fee);
        assert_eq!(pools.len(), 1, "unknown fee tier");
    }
    let source = &bundle.fixture.state_anchor;
    let mut snapshot: Snapshot = serde_json::from_str(include_str!(
        "../../../test/fixtures/evm/baseline.json"
    )).unwrap();
    snapshot.source = "CONTROLLED_GANACHE_V3_LOCAL_EVM".into();
    snapshot.reference.adapter_set_hash = hash(&vec![&pools[0].adapter_version]).unwrap();
    snapshot.pools = pools;
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let block = &mut snapshot.reference.block;
    block.chain_key = source.chain_key.clone();
    block.number_or_slot = source.block_number;
    block.timestamp_ms = source.timestamp * 1000;
    block.hash = source.block_hash.clone();
    block.parent_hash = source.parent_hash.clone();
    let api = xone_quote_api::Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ready = serde_json::json!({
        "url":format!("http://{}",listener.local_addr().unwrap()),
        "simulator":ARBITRUM_V3_SIMULATOR_VERSION
    });
    fs::write(dir.join("ready.tmp"), ready.to_string()).unwrap();
    fs::rename(dir.join("ready.tmp"), dir.join("ready.json")).unwrap();
    axum::serve(listener, api.handler()).await.unwrap();
}
