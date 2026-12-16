//! Actual HTTP and same-executable worker over a retained original Router bank.
//! Path preparation uses a controlled RPC header over retained accounts.
//! No external RPC, signing, or transaction submission.
#[path = "../../execution-preparation/tests/support/evm_rpc_fixture.rs"]
mod bank;
#[path = "../tests/support/fixture_policy.rs"]
mod fixture_policy;
#[path = "evm_dynamic_fee_harness/joint.rs"]
mod joint;
use serde_json::{json, Value};
use xone_domain::{hash, Snapshot};
use xone_simulation::{evm_fixture::*, worker::LocalSimulationBundle};

#[tokio::main]
async fn main() {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() == 2 && args[1] == "--evm-simulation-worker" {
        if let Err(error) = xone_simulation::worker::run_stdio() {
            eprintln!("{}", error.0);
            std::process::exit(1);
        }
        return;
    }
    assert!((2..=3).contains(&args.len()), "INFO_PATH [FRONTEND_ORIGIN]");
    let info_path = std::path::Path::new(&args[1]);
    let bundle_path = info_path.with_extension("state.json");
    let (bound, mut pools, mut rpc, mut original) = bank::fixture();
    let mut context = bound.plan.context;
    let mut reference = bound.plan.snapshot;
    let mut sell_amount = bound.plan.allocation.sell_amount;
    let mut buy_amount = bound.plan.allocation.gross_buy_amount;
    let prepared_http = std::env::var("XONE_EVM_PREPARED_HTTP").ok();
    let approval_state: Option<Value> = std::env::var_os("XONE_EVM_APPROVAL_STATE").map(|path| {
        assert_eq!(prepared_http.as_deref(), Some("bank"));
        assert!(std::env::var("XONE_EVM_PATH_CASE").is_ok());
        assert!(std::env::var_os("XONE_CANDIDATE_COST_CORPUS").is_none());
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
    });
    let mut path_case = None;
    if let Ok(case_id) = std::env::var("XONE_EVM_PATH_CASE") {
        let raw = if let Ok(path) = std::env::var("XONE_CANDIDATE_COST_CORPUS") {
            std::fs::read_to_string(path).unwrap()
        } else {
            include_str!("../../../test/contracts/v2-path-execution.json").into()
        };
        let mut doc: Value = serde_json::from_str(&raw).unwrap();
        let c = doc["cases"]
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .find(|c| c["id"] == case_id)
            .expect("declared path case");
        if let Some(state) = &approval_state {
            bank::apply_approval_state(c, state);
        }
        let f = &c["fixture"];
        original = f.clone();
        original["transaction_context"] = c["transaction_context"].clone();
        pools = serde_json::from_value(c["pools"].clone()).unwrap();
        rpc.executor = serde_json::from_value(c["executor"].clone()).unwrap();
        rpc.genesis_hash = f["state_anchor"]["genesis_hash"].as_str().unwrap().into();
        context.caller = c["transaction"]["from"].as_str().unwrap().into();
        context.recipient = c["recipient"].as_str().unwrap().into();
        let tokens = c["path"].as_array().unwrap();
        context.sell_token = tokens[0].as_str().unwrap().into();
        context.buy_token = tokens.last().unwrap().as_str().unwrap().into();
        sell_amount = c["amount_in"].as_str().unwrap().parse().unwrap();
        buy_amount = c["amount_out"].as_str().unwrap().parse().unwrap();
        reference.block.number_or_slot = f["state_anchor"]["block_number"].as_u64().unwrap();
        reference.block.hash = f["state_anchor"]["block_hash"].as_str().unwrap().into();
        reference.block.parent_hash = f["state_anchor"]["parent_hash"].as_str().unwrap().into();
        reference.block.timestamp_ms = f["state_anchor"]["timestamp"].as_u64().unwrap() * 1000;
        reference.scope_hash = xone_domain::scope_hash(&pools).unwrap();
        reference.adapter_set_hash = hash(&vec![xone_domain::v2_swap::ADAPTER]).unwrap();
        if let Some(mode) = prepared_http.as_deref() {
            assert_eq!(mode, "bank");
            assert!(std::env::var_os("XONE_CANDIDATE_COST_CORPUS").is_none());
            path_case = Some(c.clone());
        }
    }
    let mut split_executor = None;
    let mut shared_suffix_executor = None;
    let mut shared_prefix_executor = None;
    let mut shared_dag_executor = None;
    let mut approval_replay = None;
    let mut wrap_replay = None;
    let shared = std::env::var("XONE_SHARED_SUFFIX_BANK").ok();
    let prefix = std::env::var("XONE_SHARED_PREFIX_BANK").ok();
    let dag = std::env::var("XONE_SHARED_DAG_BANK").ok();
    if let Some(path) = dag
        .clone()
        .or_else(|| prefix.clone())
        .or_else(|| shared.clone())
        .or_else(|| std::env::var("XONE_SPLIT_BANK").ok())
    {
        assert!(path_case.is_none(), "prepared path cannot use a split bank");
        let report: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let mut binding = report["binding"].clone();
        let mut bank = &report["executionBank"];
        let mut run = &bank["runs"][0];
        if std::env::var_os("XONE_SPLIT_APPROVAL_REPLAY").is_some() {
            use sha2::{Digest, Sha256};
            let mode = std::env::var("XONE_SPLIT_APPROVAL_REPLAY").unwrap();
            let reset = matches!(mode.as_str(), "reset" | "wrap-reset" | "wrap-router-reset");
            let wrapping = mode.starts_with("wrap");
            let combined = wrapping && mode != "wrap";
            bank = &bank[match mode.as_str() {
                "wrap-router-reset" => "wrapRouterResetReplay",
                "wrap-router-approval" => "wrapRouterApprovalReplay",
                "wrap-reset" => "wrapResetApprovalReplay",
                "wrap-approval" => "wrapApprovalReplay",
                "wrap" => "wrapReplay",
                "reset" => "resetApprovalReplay",
                _ => "approvalReplay",
            }];
            let anchor = &bank["state_anchor"];
            binding["block"] = json!({"chain_key":anchor["chain_key"],"number_or_slot":anchor["block_number"],"hash":anchor["block_hash"],"parent_hash":anchor["parent_hash"],"timestamp_ms":anchor["timestamp"].as_u64().unwrap()*1000});
            for pool in binding["pools"].as_array_mut().unwrap() {
                let swap = &mut pool["v2"]["swap"];
                swap["bank_block_hash"] = anchor["block_hash"].clone();
                swap["bank_block_number"] = anchor["block_number"].clone();
                swap["bank_unix_timestamp"] = anchor["timestamp"].clone();
            }
            let runs = &bank["sequences"][0]["runs"];
            run = &runs[0];
            let token = &run["to"];
            let code = bank["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|a| a["address"] == *token)
                .unwrap()["code"]
                .as_str()
                .unwrap();
            let first_approval = &runs[usize::from(combined)];
            let exact = &runs[usize::from(combined) + usize::from(reset)];
            let swap = &runs[usize::from(combined) + usize::from(reset) + 1];
            if wrapping {
                let swap = &runs[1];
                wrap_replay=Some(serde_json::from_value(json!({"caller":binding["caller"],"sequence":{"wrapper":token,"deposit_context":run["transaction_context"],"swap_environment":swap["execution_environment"]},"swap_context":swap["transaction_context"]})).unwrap());
            }
            if !wrapping || combined {
                let mut sequence = json!({"token_code_sha256":hex::encode(Sha256::digest(hex::decode(&code[2..]).unwrap())),"approval_context":exact["transaction_context"],"swap_environment":swap["execution_environment"]});
                if reset {
                    sequence["reset"] = json!({"context":first_approval["transaction_context"],"approval_environment":exact["execution_environment"]});
                }
                approval_replay = Some(serde_json::from_value(json!({"token":token,"caller":binding["caller"],"sequence":sequence,"swap_context":swap["transaction_context"]})).unwrap());
            }
        }
        let ex: xone_execution_plan::ordered_v2::SplitExecutor =
            serde_json::from_value(binding["executor"].clone()).unwrap();
        rpc.executor = ex.router.clone();
        if dag.is_some() || prefix.is_some() || shared.is_some() {
            if dag.is_some() {
                shared_dag_executor = Some(ex);
            } else if prefix.is_some() {
                shared_prefix_executor = Some(ex);
            } else {
                shared_suffix_executor = Some(ex);
            }
            if let Some(ordered) = binding.get("orderedExecutor") {
                split_executor = Some(serde_json::from_value(ordered.clone()).unwrap());
            }
        } else {
            split_executor = Some(ex);
        }
        reference.block = serde_json::from_value(binding["block"].clone()).unwrap();
        pools = serde_json::from_value(binding["pools"].clone()).unwrap();
        reference.scope_hash = xone_domain::scope_hash(&pools).unwrap();
        reference.adapter_set_hash = hash(&vec![xone_domain::v2_swap::ADAPTER]).unwrap();
        context.chain_key = reference.block.chain_key.clone();
        rpc.chain_key = context.chain_key.clone();
        rpc.genesis_hash = bank["state_anchor"]["genesis_hash"]
            .as_str()
            .unwrap()
            .into();
        context.caller = binding["caller"].as_str().unwrap().into();
        context.recipient = binding["recipient"].as_str().unwrap().into();
        let path = binding["cases"][0]["legs"][0]["tokens"].as_array().unwrap();
        context.sell_token = path[0].as_str().unwrap().into();
        context.buy_token = path.last().unwrap().as_str().unwrap().into();
        sell_amount = binding["cases"][0]["input"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        let output_case = if dag.is_some() {
            1
        } else if shared.is_some() {
            0
        } else {
            2
        };
        buy_amount = binding["cases"][output_case]["output"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        original = json!({"state_anchor":bank["state_anchor"],"accounts":bank["accounts"],"execution_environment":run["execution_environment"],"transaction_context":run["transaction_context"]});
    }
    let mut fixture: FixtureState = serde_json::from_value(json!({
        "schema_version":1,"state_anchor":original["state_anchor"],
        "execution_environment":original["execution_environment"],"accounts":original["accounts"],"block_hashes":[]
    })).unwrap();
    let native_alias = std::env::var("XONE_EVM_COINBASE_ALIAS").ok().as_deref() == Some("1");
    if native_alias {
        fixture.execution_environment.coinbase = context.caller.clone();
        fixture.execution_environment.block_hash =
            format!("0x{}", hash(&json!({
            "kind":"COUNTERFACTUAL_LOCAL_COINBASE_ALIAS",
            "source":fixture.state_anchor.block_hash,"environment":fixture.execution_environment
        })).unwrap());
    }
    let original_tx: TransactionContext =
        serde_json::from_value(original["transaction_context"].clone()).unwrap();
    let mut rpc_task = None;
    if let Some(case) = &path_case {
        // The path corpus has no pre-block header. Use the execution base
        // fee consistently for both the controlled RPC and the worker.
        fixture.state_anchor.base_fee_per_gas =
            Some(fixture.execution_environment.base_fee.clone());
        let header = approval_state.as_ref().map(|state| &state["header"]);
        let (ready, task) = bank::serve_path(case, header).await;
        rpc = ready;
        rpc_task = Some(task);
    } else if let Some(mode) = prepared_http.as_deref() {
        let value = original["evidence"]["preblock_header"]["baseFeePerGas"]
            .as_str()
            .unwrap();
        let amount = u64::from_str_radix(&value[2..], 16).unwrap();
        fixture.state_anchor.base_fee_per_gas = Some(amount.to_string().parse().unwrap());
        let (_, _, ready, _, task) = bank::serve(mode).await;
        rpc = ready;
        rpc_task = Some(task);
    }
    let max_fee = original_tx.gas_price.clone();
    let use_split_bank = split_executor.is_some()
        || shared_suffix_executor.is_some()
        || shared_prefix_executor.is_some()
        || shared_dag_executor.is_some();
    let mut bundle = LocalSimulationBundle {
        mixed_executor: None,
        v3_executor: None,
        wrap_replay,
        approval_replay,
        split_executor,
        shared_suffix_executor,
        shared_prefix_executor,
        shared_dag_executor,
        schema_version: 1,
        op_attributes_calldata: None,
        executor: Some(rpc.executor.clone()),
        fixture,
        transaction_context: TransactionContext {
            max_priority_fee_per_gas: if use_split_bank {
                original_tx.max_priority_fee_per_gas.clone()
            } else if std::env::var("XONE_EVM_LEGACY_FEE").ok().as_deref() == Some("1") {
                None
            } else {
                Some("1".parse().unwrap())
            },
            ..original_tx
        },
    };
    if let Ok(path) = std::env::var("XONE_OP_API_SOURCE") {
        assert!(
            prepared_http.is_none()
                && !native_alias
                && std::env::var("XONE_EVM_PATH_CASE").is_err()
        );
        let source: xone_simulation::worker::WorkerRequest =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let (ctx, snap, input, output, executor) = match (&source.bound, &source.exact_out_bound) {
            (Some(b), None) => (
                &b.plan.context,
                &b.plan.snapshot,
                &b.plan.allocation.sell_amount,
                &b.plan.allocation.gross_buy_amount,
                &b.executor,
            ),
            (None, Some(b)) => (
                &b.plan.context,
                &b.plan.snapshot,
                &b.plan.allocation.required_input,
                &b.plan.allocation.target_output,
                &b.executor,
            ),
            _ => panic!("one BOUND mode required"),
        };
        context = ctx.clone();
        reference = snap.clone();
        sell_amount = input.clone();
        buy_amount = output.clone();
        pools = source.pools.clone();
        rpc.chain_key = context.chain_key.clone();
        rpc.genesis_hash = source.fixture.state_anchor.genesis_hash.clone();
        rpc.executor = executor.clone();
        bundle = LocalSimulationBundle {
            mixed_executor: None,
            v3_executor: None,
            wrap_replay: None,
            approval_replay: None,
            split_executor: None,
            shared_suffix_executor: None,
            shared_prefix_executor: None,
            shared_dag_executor: None,
            schema_version: 1,
            fixture: source.fixture,
            executor: Some(executor.clone()),
            transaction_context: source.transaction_context,
            op_attributes_calldata: Some(source.op_user.unwrap().attributes_calldata),
        };
    }
    if std::env::var_os("XONE_SPLIT_NO_EXECUTOR").is_some() {
        bundle.split_executor = None;
    }
    if std::env::var_os("XONE_SHARED_SUFFIX_NO_EXECUTOR").is_some() {
        bundle.shared_suffix_executor = None;
    }
    if std::env::var_os("XONE_SHARED_PREFIX_NO_EXECUTOR").is_some() {
        bundle.shared_prefix_executor = None;
    }
    if std::env::var_os("XONE_SHARED_DAG_NO_EXECUTOR").is_some() {
        bundle.shared_dag_executor = None;
    }
    std::fs::write(&bundle_path, serde_json::to_vec(&bundle).unwrap()).unwrap();
    let mut config = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    config.token = "dynamic-fee-http-local-test-20261117".into();
    let joint_bank = std::env::var_os("XONE_JOINT_SOLANA_DIR").map(|directory| {
        assert!(dag.is_some() && prepared_http.is_none() && args.len() == 2);
        joint::Bank::read(std::path::Path::new(&directory), &config)
    });
    if bundle.op_attributes_calldata.is_some() || use_split_bank {
        let mut chain = config
            .config
            .chains
            .iter()
            .find(|c| c.key.starts_with("evm:"))
            .unwrap()
            .clone();
        chain.key = rpc.chain_key.clone();
        config.config.chains = vec![chain];
    } else {
        config.config.chains.retain(|c| c.key == rpc.chain_key);
    }
    config.config.chains[0].genesis_hash = rpc.genesis_hash;
    if let Ok(endpoint) = std::env::var("XONE_SHARED_NODE_RPC") {
        config.config.chains[0].rpc_urls = vec![endpoint];
    }
    if std::env::var_os("XONE_SHARED_RPC_REFRESH").is_some() {
        config.config.simulation.evm_cancun_verified_rpc_state = true;
        config.config.simulation.evm_cancun_verified_chain = config.config.chains[0].key.clone();
    }
    if prepared_http.is_some() {
        config.config.chains[0].rpc_urls = vec![rpc.url.clone()];
        config.config.api.evm_preparation.insert(
            config.config.chains[0].key.clone(),
            xone_config::EvmPreparationConfig {
                router: rpc.executor.target.clone(),
                router_code_sha256: rpc.executor.code_sha256.clone(),
                factory: rpc.executor.factory.clone(),
                factory_code_sha256: rpc.executor.factory_code_sha256.clone(),
                token_code_sha256: rpc.token_code_sha256.clone(),
                timeout_ms: rpc.timeout_ms,
                max_calls: rpc.max_calls,
                max_response_bytes: rpc.max_response_bytes,
            },
        );
    }
    config.config.simulation.backend = "revm-fixture".into();
    config.config.simulation.state_file = bundle_path.to_str().unwrap().into();
    config.config.simulation.allowed_targets = vec![rpc.executor.target];
    config.config.simulation.max_state_bytes = 8 * 1024 * 1024;
    config.config.simulation.max_state_reads = 8192;
    config.config.simulation.max_instructions = 2_000_000;
    config.config.simulation.max_memory_bytes = 64 * 1024 * 1024;
    config.config.simulation.timeout_ms = 15000;
    config.config.simulation.max_gas = 15_000_000;
    config.config.simulation.concurrency = 1;
    if let Ok(path) = std::env::var("XONE_NATIVE_VALUATION_CONFIG") {
        config.config.simulation.native_valuation =
            Some(serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap());
    }
    if let Ok(max) = std::env::var("XONE_CANDIDATE_COST_MAX_PLANS") {
        config.config.simulation.candidate_cost_max_plans = max.parse().unwrap();
    }
    config.config.api.quote_timeout_ms = 15000;
    config.config.routing.quote_ttl_ms = std::env::var("XONE_QUOTE_TTL_MS")
        .map(|value| value.parse().unwrap())
        .unwrap_or(60000);
    config.config.routing.max_splits = 1;
    let direct_limit = std::env::var("XONE_DIRECT_LIMIT");
    if let Ok(limit @ ("1" | "fee-seed")) = direct_limit.as_deref() {
        assert!(!use_split_bank && std::env::var_os("XONE_CANDIDATE_COST_CORPUS").is_some());
        config.config.routing.max_candidates = if limit == "fee-seed" { 3 } else { 2 };
    }
    for split in bundle
        .split_executor
        .iter()
        .chain(bundle.shared_suffix_executor.iter())
        .chain(bundle.shared_prefix_executor.iter())
        .chain(bundle.shared_dag_executor.iter())
    {
        config
            .config
            .simulation
            .allowed_targets
            .push(split.target.clone());
    }
    if use_split_bank {
        config.config.routing.max_splits = 2;
        config.config.routing.split_parts = 2;
        config.config.api.quote_timeout_ms = 60000;
    }
    if use_split_bank || matches!(direct_limit.as_deref(), Ok("1" | "fee-seed")) {
        if let Ok(limit) = std::env::var("XONE_ALLOCATION_EVALUATIONS") {
            config.config.routing.max_allocation_evaluations = Some(limit.parse().unwrap());
        }
    }
    if dag.is_some() {
        config.config.routing.max_hops = 4;
    }
    let request = json!({"chainKey":context.chain_key,"kind":"EXACT_IN",
        "sellToken":context.sell_token,"buyToken":context.buy_token,
        "sellAmount":sell_amount,"caller":context.caller,
        "recipient":context.recipient,"slippageBps":50,"verification":"FAST"});
    let exact_out_request = json!({"chainKey":context.chain_key,"kind":"EXACT_OUT",
        "sellToken":context.sell_token,"buyToken":context.buy_token,
        "buyAmount":buy_amount,
        "maxSellAmount":xone_domain::Amount::checked(&sell_amount.0*2u64).unwrap(),
        "caller":context.caller,"recipient":context.recipient,
        "slippageBps":50,"verification":"FAST"});
    let snapshot = Snapshot {
        reference,
        pools,
        source: if approval_state.is_some() {
            "CONTROLLED_ROUTER_PATH_APPROVAL_LEDGER".into()
        } else if path_case.is_some() {
            "RETAINED_ROUTER_PATH_ACCOUNTS_SYNTHETIC_RPC_HEADER".into()
        } else {
            "RETAINED_ORIGINAL_ROUTER_PROVIDED_BANK".into()
        },
        history_gaps: vec![],
        history_gap_archive: None,
    };
    if args.len() == 3 {
        config.config.api.cors_allowed_origins = vec![args[2].clone()];
    }
    if let Some(bank) = &joint_bank {
        bank.configure(&mut config);
    }
    let api = xone_quote_api::Api::new(fixture_policy::bind(config)).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut info: Value = json!({"api":format!("http://{}",listener.local_addr().unwrap()),
        "token":api.config.token,"request":request,"exactOutRequest":exact_out_request,"maxFeePerGas":max_fee,
        "executionBaseFee":bundle.fixture.execution_environment.base_fee,
        "executionCoinbase":bundle.fixture.execution_environment.coinbase,
        "counterfactualCoinbaseAlias":native_alias,
        "bundleHash":hash(&bundle).unwrap(),"unsigned":true,"submitted":false});
    if let Some(case) = path_case {
        info["pathCase"] = json!({"id":case["id"],"kind":case["kind"],
            "path":case["path"],"syntheticHeader":approval_state.is_none()});
    }
    let handler = if let Some(bank) = joint_bank {
        api.replica.install_baseline(bank.snapshot).unwrap();
        info["solanaRequest"] = bank.request;
        info["evmConcurrency"] = json!(api.config.config.simulation.concurrency);
        api.handler()
            .layer(axum::middleware::from_fn(joint::quotes_only))
    } else {
        api.handler()
    };
    // Readers use the presence of info_path as the startup signal.
    let mut ready = tempfile::NamedTempFile::new_in(info_path.parent().unwrap()).unwrap();
    serde_json::to_writer_pretty(ready.as_file_mut(), &info).unwrap();
    ready.persist(info_path).unwrap();
    axum::serve(listener, handler)
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await
        .unwrap();
    if let Some(task) = rpc_task {
        task.abort();
    }
}
