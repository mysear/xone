//! An empty template must get its code from the preparation selected for
//! this request. Never reuse an older entry, even for the same quote.
use super::*;

pub(super) async fn check(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    discovery: &Value,
    old_path: &str,
    source: &Value,
    mut template: LocalSimulationBundle,
    worker: &Path,
) -> Value {
    template.fixture.accounts.clear();
    template.transaction_context.nonce += 1;
    template.transaction_context.gas_limit -= 1;
    let server = configured(api, &template, worker);
    let chain = chain_options(&server).await;
    let options = &chain["pools"][0]["execution"];
    for flag in [
        "pancakeBlockContextRefresh",
        "pancakeStorageDiscovery",
        "pancakeStorageDiscoveryRequired",
        "pancakePreparedCodeRequired",
    ] {
        assert_eq!(options[flag], true, "{flag}");
    }
    assert_eq!(options["evmIndependentLocalSimulation"], false);
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true,
        "refreshPancakeSourceState":true,"refreshPancakeBlockContext":true,
        "discoverPancakeStorage":true});
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    let quote = &discovery["quote"];
    let binding = &discovery["prepared"]["binding"];
    let id = quote["quoteId"].as_str().unwrap();
    let prepare = format!("/v1/quotes/{id}/prepare-evm");
    let fees = &discovery["fees"];
    let (status, rejected) = post(&server, old_path, &request, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "SIMULATION_ANCHOR_MISMATCH");

    rpc.expect(quote, binding, Mode::WrongPoolCode);
    let (status, rejected) = post(&server, &prepare, fees, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_RPC_CODE_CHANGED");

    // The ordinary payload fits in 64 KiB. This preparation's five hex
    // runtimes already exceed it, so the additional charge must fail.
    let mut limited = server.clone();
    limited.evm_preparation_budget = Arc::new(tokio::sync::Semaphore::new(64 * 1024));
    rpc.expect(quote, binding, Mode::Ready);
    let (status, rejected) = post(&limited, &prepare, fees, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_CACHE_LIMIT");
    assert_eq!(
        limited.evm_preparation_budget.available_permits(),
        64 * 1024
    );

    let available = || server.evm_preparation_budget.available_permits();
    let initial = available();
    rpc.expect(quote, binding, Mode::Ready);
    let (status, prepared) = post(&server, &prepare, fees, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", prepared["error"]);
    assert_eq!(prepared["ready"], true);
    assert!(initial - available() > 64 * 1024);
    assert!(prepared["unsignedTransaction"] == discovery["prepared"]["unsignedTransaction"]);
    let digest = prepared["preparationHash"].as_str().unwrap();
    let path = format!("/v1/quotes/{id}/preparations/{digest}/simulate-evm");
    let mut missing = request.clone();
    missing
        .as_object_mut()
        .unwrap()
        .remove("discoverPancakeStorage");
    let (status, rejected) = post(&server, &path, &missing, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "INVALID_SIMULATION_REQUEST");

    let reset = |proofs: &Value| {
        rpc.source(&source["stateRoot"], proofs, false);
        rpc.child_headers(&source["child"], &source["child"]);
        rpc.discovery(&source["discovery"]);
    };
    let mut wrong = source["accounts"].clone();
    wrong[pancake_v3::ROUTER]["codeHash"] = json!(format!("0x{:064x}", 919));
    reset(&wrong);
    let (status, rejected) = post(&server, &path, &request, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH");
    assert!(rpc.proof_reads() > 0);
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before
    );

    reset(&source["accounts"]);
    let (status, evidence) = post(&server, &path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(
        (rpc.hint_reads(), rpc.child_reads(), rpc.proof_reads()),
        (8, 2, 8)
    );
    let reference = &discovery["evidence"];
    let mut proof = reference["sourceAccountProofs"].clone();
    proof["preparedCode"] =
        json!({"scope":"PREPARATION_RPC_CODE","contracts":5,"preparationHash":digest});
    assert_eq!(evidence["sourceAccountProofs"], proof);
    assert_eq!(evidence["apiPreparationHash"], digest);
    assert_eq!(
        evidence["rpcPreparationHash"],
        prepared["rpcPreparation"]["rpc_preparation_hash"]
    );
    for key in [
        "workerHash",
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

    // Replace the prepared entry without retaining any code. Its previous
    // memory reservation must be released and the empty template unusable.
    rpc.expect(quote, binding, Mode::Ready);
    let (status, replacement) = post(api, &prepare, fees, true).await;
    assert_eq!(status, StatusCode::OK);
    assert!(initial - available() <= 64 * 1024);
    let new_digest = replacement["preparationHash"].as_str().unwrap();
    let replaced = format!("/v1/quotes/{id}/preparations/{new_digest}/simulate-evm");
    let (status, rejected) = post(&server, &replaced, &request, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "SIMULATION_ANCHOR_MISMATCH");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    let mut output = discovery.clone();
    output["chain"] = chain;
    output["prepared"] = prepared;
    output["evidence"] = evidence;
    output
}
