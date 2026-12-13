//! Exercise a fresh Router configured without any file-backed EVM state.
use super::*;

pub(super) async fn check(
    original: &Api,
    rpc: &pancake_rpc::Rpc,
    snapshot: Snapshot,
    case: &Value,
    row: &Value,
    code: &Value,
    worker: &Path,
) -> Value {
    let mut config = (*original.config).clone();
    let sim = &mut config.config.simulation;
    sim.backend = "revm-fixture".into();
    sim.max_state_bytes = 8 << 20;
    sim.max_state_reads = 20_000;
    sim.max_instructions = 2_000_000;
    sim.max_memory_bytes = 16 << 20;
    sim.concurrency = 1;
    sim.allowed_targets.clear();
    sim.evm_profiles = serde_json::from_value(json!({
        "evm:56":{"pancake_prepared_rpc":true,"allowed_targets":[pancake_v3::ROUTER]}
    }))
    .unwrap();
    assert!(sim.state_file.is_empty() && sim.evm_profiles["evm:56"].state_file.is_empty());
    config.config.validate("dex-router").unwrap();
    let mut server = Api::new(config).unwrap();
    assert!(server.local_simulation.is_none() && server.evm_simulations.is_empty());
    server
        .pancake_rpc
        .as_mut()
        .unwrap()
        .set_test_worker(worker.to_owned());
    server.replica.install_baseline(snapshot).unwrap();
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
    let tokens = &server
        .config
        .config
        .api
        .pancake_v3_preparation
        .as_ref()
        .unwrap()
        .token_code_sha256;
    let (quote, binding) =
        bound_quote(&server, &case["request"], tokens, &options["evmRouter"]).await;
    assert_eq!(quote["snapshotRef"], code["quote"]["snapshotRef"]);
    let id = quote["quoteId"].as_str().unwrap();
    rpc.expect(&quote, &binding, Mode::Ready);
    let (status, prepared) = post(
        &server,
        &format!("/v1/quotes/{id}/prepare-evm"),
        &case["fees"],
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?}", prepared["error"]);
    assert_eq!(prepared["ready"], true);
    let digest = prepared["preparationHash"].as_str().unwrap();
    let path = format!("/v1/quotes/{id}/preparations/{digest}/simulate-evm");
    let review_path = format!("/v1/quotes/{id}/preparations/{digest}/review-evm");
    let wrong = json!({"simulationReviewHash":"a".repeat(64)});
    let (status, rejected) = post(&server, &review_path, &wrong, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_REVIEW_MISMATCH");
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true,
        "refreshPancakeSourceState":true,"refreshPancakeBlockContext":true,
        "discoverPancakeStorage":true});
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    assert_eq!(
        post(&server, &path, &request, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, rejected) = post(&server, &path, &json!({}), true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "INVALID_SIMULATION_REQUEST");

    let source = &row["source"];
    let reset = |proofs: &Value, after: &Value| {
        rpc.source(&source["stateRoot"], proofs, false);
        rpc.child_headers(&source["child"], after);
        rpc.discovery(&source["discovery"]);
    };
    let mut bad = source["accounts"].clone();
    bad[pancake_v3::ROUTER]["accountProof"][0] = json!("0xc0");
    reset(&bad, &source["child"]);
    let (status, rejected) = post(&server, &path, &request, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH");
    reset(&source["accounts"], &source["replacement"]);
    let (status, rejected) = post(&server, &path, &request, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_NODE_RECEIPT_REORGED");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before
    );

    reset(&source["accounts"], &source["child"]);
    let (status, evidence) = post(&server, &path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(
        (rpc.hint_reads(), rpc.child_reads(), rpc.proof_reads()),
        (8, 2, 8)
    );
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    assert!(server.local_simulation.is_none() && server.evm_simulations.is_empty());
    let reference = &code["evidence"];
    let mut proof = reference["sourceAccountProofs"].clone();
    proof["preparedCode"]["preparationHash"] = digest.into();
    assert_eq!(evidence["sourceAccountProofs"], proof);
    assert_eq!(evidence["apiPreparationHash"], digest);
    assert_eq!(
        evidence["rpcPreparationHash"],
        prepared["rpcPreparation"]["rpc_preparation_hash"]
    );
    for key in [
        "workerHash",
        "transactionContext",
        "executionBaseFee",
        "executionCoinbase",
    ] {
        assert!(evidence[key] == reference[key], "{key}");
    }
    for flag in [
        "verified",
        "productionReady",
        "independentExecutionVerified",
    ] {
        assert_eq!(evidence[flag], false);
    }
    for key in [
        "actual_input_consumed",
        "actual_buy_amount",
        "balances",
        "refund",
        "unused_input_budget",
    ] {
        assert!(
            evidence["outcome"][key] == reference["outcome"][key],
            "{key}"
        );
    }
    assert!(evidence["preparedExecution"]["simulation"] == evidence["outcome"]);
    let out: SimulationOutcome = serde_json::from_value(evidence["outcome"].clone()).unwrap();
    assert!(out.matches_plan && out.signed_transaction_hash.is_none());
    pancake_revm::compare_settlement(&out, row, quote["kind"] == "EXACT_OUT");
    // A new quote may change the deadline and thus the intrinsic gas.
    check_fees(&out, row, &case["prepared"], &prepared);
    let review_hash = hash(&json!({
        "quoteId":id, "apiPreparationHash":digest,
        "commitmentHash":evidence["preparedExecution"]["commitment_hash"],
        "bundleHash":evidence["bundleHash"], "workerHash":evidence["workerHash"],
        "sourceAccountProofs":evidence["sourceAccountProofs"]
    }))
    .unwrap();
    assert_eq!(evidence["simulationReviewHash"], review_hash);
    let body = json!({"simulationReviewHash":review_hash});
    assert_eq!(
        post(&server, &review_path, &body, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    for invalid in [
        json!({}),
        json!([review_hash]),
        json!({"simulationReviewHash":"A".repeat(64)}),
        json!({"simulationReviewHash":review_hash,"persistBinding":true}),
    ] {
        let (status, rejected) = post(&server, &review_path, &invalid, true).await;
        assert!(!status.is_success());
        assert_eq!(rejected["error"], "EVM_PREPARATION_REQUEST_INVALID");
    }
    let (status, rejected) = post(&server, &review_path, &wrong, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_REVIEW_MISMATCH");
    let mut changed = server.clone();
    Arc::make_mut(&mut changed.config)
        .config
        .simulation
        .timeout_ms += 1;
    let (status, rejected) = post(&changed, &review_path, &body, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "QUOTE_EXECUTION_BINDING_MISMATCH");
    let (status, review) = post(&server, &review_path, &body, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        review,
        json!({"quoteId":id,"apiPreparationHash":digest,
        "simulationReviewHash":review_hash,"productionReady":false,"submitted":false})
    );
    assert_eq!(
        post(&server, &review_path, &body, true).await,
        (StatusCode::OK, review.clone())
    );
    // Reproduce an identical preparation deterministically. A fresh HTTP
    // capture would normally include a different observedAtMs.
    let selected = preparation::select(&server, id).unwrap();
    let original = selected.prepared().unwrap();
    let replacement = Prepared::store(
        &server,
        original.hash.clone(),
        original.rpc_hash.clone(),
        (*original.input).clone(),
    )
    .unwrap();
    assert!(!original.same_entry(&replacement));
    match selected {
        local_simulation::Selection::ExactIn(_) => {
            server
                .cache
                .lock()
                .unwrap()
                .get_mut(id)
                .unwrap()
                .evm_preparation = Some(replacement);
        }
        local_simulation::Selection::ExactOut(_) => {
            server
                .exact_out_cache
                .lock()
                .unwrap()
                .get_mut(id)
                .unwrap()
                .evm_preparation = Some(replacement);
        }
    }
    let (status, rejected) = post(&server, &review_path, &body, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_REVIEW_MISMATCH");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    assert_eq!(
        (rpc.hint_reads(), rpc.child_reads(), rpc.proof_reads()),
        (8, 2, 8)
    );
    json!({"quote":quote, "chain":chain, "prepared":prepared,
        "request":case["request"], "fees":case["fees"], "evidence":evidence,"review":review})
}
