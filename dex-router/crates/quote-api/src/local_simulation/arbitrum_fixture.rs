//! Shared by the loopback V3 example and the ignored admission test only.
use std::{fs, path::Path};
use tokio::net::TcpListener;
use xone_domain::{hash, scope_hash, Pool, Snapshot};
use xone_simulation::{evm_fixture::V3_SWAP_SIMULATOR_VERSION, worker::LocalSimulationBundle};

pub fn load(dir: &Path, tier: Option<u64>) -> (xone_config::ConfigSnapshot, Snapshot) {
    let config = xone_config::load(dir.join("config-test.yaml"), "dex-router").unwrap();
    let bundle: LocalSimulationBundle =
        serde_json::from_slice(&fs::read(dir.join("bundle.json")).unwrap()).unwrap();
    let fee_rpc = config.config.simulation.arbitrum_fee_rpc_url.as_deref();
    let chain = bundle.fixture.state_anchor.chain_key.as_str();
    if chain == "evm:42161" {
        assert!(bundle.op_attributes_calldata.is_none());
        assert!(fee_rpc.is_some_and(|url| url.starts_with("http://127.0.0.1:")));
    } else {
        assert!(fee_rpc.is_none());
        let env = &bundle.fixture.execution_environment;
        match (chain, bundle.op_attributes_calldata.as_deref()) {
            ("evm:10" | "evm:8453", Some(attributes)) => {
                assert_eq!(chain, format!("evm:{}", env.chain_id));
                xone_simulation::worker::historical_op_attributes(env, attributes)
                    .expect("historical OP fork and L1 attributes");
            }
            ("evm:1" | "evm:31337", None) => {
                assert_eq!(chain, format!("evm:{}", env.chain_id));
                assert_eq!(bundle.transaction_context.chain_id, env.chain_id);
                assert_eq!(env.fork, "cancun");
            }
            ("evm:137", None) => assert_eq!(env.fork, "polygon-v3-local"),
            ("evm:43114", None) => assert_eq!(env.fork, "avalanche-v3-local"),
            _ => panic!("unexpected V3 harness chain"),
        }
        assert!(config.config.chains.iter().all(|c| c
            .rpc_urls
            .iter()
            .all(|u| u.starts_with("http://127.0.0.1:"))));
    }
    let mut pools: Vec<Pool> =
        serde_json::from_slice(&fs::read(dir.join("pools.json")).unwrap()).unwrap();
    pools.sort_by_key(|pool| pool.fee_numerator);
    assert_eq!(pools.len(), 2);
    assert_eq!(
        [pools[0].fee_numerator, pools[1].fee_numerator],
        [500, 3000]
    );
    assert_eq!(pools[0].adapter_version, pools[1].adapter_version);
    assert_ne!(pools[0].pool_id, pools[1].pool_id);
    if let Some(fee) = tier {
        pools.retain(|pool| pool.fee_numerator == fee);
        assert_eq!(pools.len(), 1, "unknown fee tier");
    }
    let source = &bundle.fixture.state_anchor;
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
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
    (config, snapshot)
}

pub async fn listen(dir: &Path) -> TcpListener {
    let bundle: LocalSimulationBundle =
        serde_json::from_slice(&fs::read(dir.join("bundle.json")).unwrap()).unwrap();
    let env = &bundle.fixture.execution_environment;
    let simulator = match env.fork.as_str() {
        _ if xone_simulation::worker::historical_op_fork(env).is_ok() => {
            "provided-local-state/op-signed-v1"
        }
        "cancun" => V3_SWAP_SIMULATOR_VERSION,
        _ => env.restricted_v3_version().expect("V3 local fork"),
    };
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ready = serde_json::json!({
        "url":format!("http://{}",listener.local_addr().unwrap()),
        "simulator":simulator
    });
    fs::write(dir.join("ready.tmp"), ready.to_string()).unwrap();
    fs::rename(dir.join("ready.tmp"), dir.join("ready.json")).unwrap();
    listener
}
