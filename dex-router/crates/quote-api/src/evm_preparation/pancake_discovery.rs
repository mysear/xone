//! Exercise proof-backed discovery from only the five pinned contract images.
use super::*;

pub(super) async fn check(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    context: &Value,
    path: &str,
    source: &Value,
    mut template: LocalSimulationBundle,
    worker: &Path,
) -> Value {
    template.fixture.accounts.retain(|a| a.code != "0x");
    assert_eq!(template.fixture.accounts.len(), 5);
    for account in &mut template.fixture.accounts {
        account.storage.clear();
    }
    let server = configured(api, &template, worker);
    let chain = chain_options(&server).await;
    let options = &chain["pools"][0]["execution"];
    assert_eq!(options["pancakeStorageDiscovery"], true);
    assert_eq!(options["evmIndependentLocalSimulation"], false);
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true,
        "refreshPancakeSourceState":true,"refreshPancakeBlockContext":true,
        "discoverPancakeStorage":true});
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    let child = &source["child"];
    let hints = &source["discovery"];
    let root = &source["stateRoot"];
    let proofs = &source["accounts"];
    for fault in ["dependency", "address", "key", "proof", "budget"] {
        let mut body = request.clone();
        let mut lists = hints.clone();
        let mut accounts = proofs.clone();
        let mut target = server.clone();
        let mismatch = "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH";
        let error = match fault {
            "dependency" => {
                body.as_object_mut()
                    .unwrap()
                    .remove("refreshPancakeBlockContext");
                "INVALID_SIMULATION_REQUEST"
            }
            "address" => {
                lists[1]["accessList"][0]["address"] = json!(format!("0x{:040x}", 999));
                mismatch
            }
            "key" => {
                lists[1]["accessList"][0]["storageKeys"][0] = json!("0x1");
                mismatch
            }
            "proof" => {
                let owner = lists[1]["to"].as_str().unwrap();
                let key = &lists[1]["accessList"][0]["storageKeys"][0];
                let row = accounts[owner]["storageProof"]
                    .as_array_mut()
                    .unwrap()
                    .iter_mut()
                    .find(|entry| &entry["key"] == key)
                    .unwrap();
                row["proof"][0] = json!("0xc0");
                mismatch
            }
            "budget" => {
                let mut large = template.clone();
                while large.fixture.accounts.len() < 35 {
                    let n = large.fixture.accounts.len();
                    large.fixture.accounts.push(FixtureAccount {
                        address: format!("0x{:040x}", 20_000 + n),
                        exists: false,
                        nonce: 0,
                        code: "0x".into(),
                        balance: xone_domain::Amount::zero(),
                        storage: vec![],
                    });
                }
                target = configured(api, &large, worker);
                let cfg = &mut Arc::make_mut(&mut target.config).config;
                cfg.api.pancake_v3_preparation.as_mut().unwrap().max_calls = 48;
                cfg.validate("dex-router").unwrap();
                "EVM_RPC_CALL_BUDGET"
            }
            _ => unreachable!(),
        };
        rpc.source(root, &accounts, false);
        rpc.child_headers(child, child);
        rpc.discovery(&lists);
        let (status, response) = post(&target, path, &body, true).await;
        assert!(!status.is_success(), "{fault}");
        assert_eq!(response["error"], error, "{fault}");
        assert_eq!(rpc.proof_reads() > 0, fault == "proof");
        assert_eq!(
            target.metrics.simulation_started.load(Ordering::Relaxed),
            before
        );
    }
    rpc.source(root, proofs, false);
    rpc.child_headers(child, child);
    rpc.discovery(hints);
    let (status, evidence) = post(&server, path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(rpc.hint_reads(), 8);
    assert_eq!(rpc.child_reads(), 2);
    assert_eq!(rpc.proof_reads(), 8);
    let reference = &context["evidence"];
    let mut proof = reference["sourceAccountProofs"].clone();
    // The complete template also contains three irrelevant Ledger keys
    // (sell/recipient, buy/caller and buy/allowance) for the reverse trade.
    let slots = proof["storageSlots"].as_u64().unwrap() - 3;
    proof["storageSlots"] = slots.into();
    proof["storageDiscovery"] = json!({"scope":"PANCAKE_V3_ACCESS_LIST_AND_LAYOUT",
        "accessListCalls":8,"addedSlots":slots});
    assert_eq!(evidence["sourceAccountProofs"], proof);
    assert_ne!(evidence["bundleHash"], reference["bundleHash"]);
    for key in [
        "workerHash",
        "apiPreparationHash",
        "rpcPreparationHash",
        "bindingHash",
        "transaction",
        "transactionContext",
        "verified",
        "productionReady",
        "independentExecutionVerified",
    ] {
        assert!(evidence[key] == reference[key], "{key}");
    }
    for key in [
        "actual_input_consumed",
        "actual_buy_amount",
        "balances",
        "execution",
        "native_fees",
        "refund",
        "unused_input_budget",
        "matches_plan",
    ] {
        assert!(
            evidence["outcome"][key] == reference["outcome"][key],
            "{key}"
        );
    }
    assert!(evidence["preparedExecution"]["simulation"] == evidence["outcome"]);
    assert_eq!(
        hash(server.local_simulation.as_ref().unwrap().fixture()).unwrap(),
        hash(&template.fixture).unwrap()
    );
    let (status, response) = post(&server, path, &json!({}), true).await;
    assert!(!status.is_success());
    assert_eq!(response["error"], "SIMULATION_ANCHOR_MISMATCH");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    let mut output = context.clone();
    output["chain"] = chain;
    output["evidence"] = evidence;
    output
}
