//! Exercise the prepared endpoint with the same approved quote and preparation
//! that supplied the wallet's transaction. Only the local simulation bundle
//! changes between the four controlled Ganache banks.
use super::*;
use sha2::{Digest, Sha256};
use std::path::Path;
use xone_simulation::worker::{executable_sha256, LocalSimulationBundle};

#[path = "pancake_header.rs"]
mod pancake_header;

pub(super) async fn chain_options(api: &Api) -> Value {
    let response = api
        .handler()
        .oneshot(
            HttpRequest::builder()
                .uri("/v1/quote-options")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(axum::body::Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let options: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    options["chains"][0].clone()
}

fn configured(api: &Api, bundle: &LocalSimulationBundle, worker: &Path) -> Api {
    let file = tempfile::NamedTempFile::new().unwrap();
    serde_json::to_writer(file.as_file(), bundle).unwrap();
    let mut api = api.clone();
    let config = Arc::make_mut(&mut api.config);
    let sim = &mut config.config.simulation;
    sim.backend = "revm-fixture".into();
    sim.state_file = file.path().to_str().unwrap().into();
    sim.allowed_targets = vec![pancake_v3::ROUTER.into()];
    sim.max_state_bytes = 8 << 20;
    sim.max_state_reads = 20_000;
    sim.max_instructions = 2_000_000;
    sim.max_memory_bytes = 16 << 20;
    sim.concurrency = 1;
    config.config.validate("dex-router").unwrap();
    let mut backend = local_simulation::LocalSimulation::load(config)
        .unwrap()
        .legacy
        .unwrap();
    // A libtest binary cannot dispatch the normal --evm-simulation-worker flag.
    Arc::get_mut(&mut backend)
        .unwrap()
        .set_test_worker(worker.to_owned());
    api.local_simulation = Some(backend);
    api
}

pub(super) async fn check(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    cases: &[Value],
    report: &Value,
    snapshot: &Snapshot,
    codes: &pancake_rpc::Codes,
    worker: &Path,
    key: &secp256k1::SecretKey,
) {
    let pool = &snapshot.pools[0];
    let worker = worker.canonicalize().unwrap();
    let digest = executable_sha256(&worker).unwrap();
    let mut rows = Vec::new();
    let mut proven = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let p = &case["prepared"];
        let id = p["quoteId"].as_str().unwrap();
        let hash_id = p["preparationHash"].as_str().unwrap();
        let path = format!("/v1/quotes/{id}/preparations/{hash_id}/simulate-evm");
        let selected = preparation::select(api, id).unwrap();
        let input = selected.prepared().unwrap().worker_input();
        let row = &report["results"][i];
        let bundle: LocalSimulationBundle = serde_json::from_value(json!({
            "schema_version":1, "fixture":row["fixture"], "executor":pancake_v3::executor(),
            "transaction_context":input.transaction_context()
        }))
        .unwrap();

        // A same-height and same-block-hash fixture with a different state
        // root or source base fee must fail before the worker is dispatched.
        if i < 2 {
            let mut wrong = bundle.clone();
            if i == 0 {
                wrong.fixture.state_anchor.state_root = Some(format!("0x{:064x}", 999));
            } else {
                wrong.fixture.state_anchor.base_fee_per_gas = Some(xone_domain::Amount::zero());
            }
            let bad = configured(api, &wrong, &worker);
            let before = bad.metrics.simulation_started.load(Ordering::Relaxed);
            let (status, body) = post(&bad, &path, &json!({}), true).await;
            assert!(status.is_client_error());
            assert_eq!(body["error"], "SIMULATION_ANCHOR_MISMATCH");
            assert_eq!(
                bad.metrics.simulation_started.load(Ordering::Relaxed),
                before
            );
        }
        let server = configured(api, &bundle, &worker);
        preparation::check_ordered_quote(&server, id, &selected).unwrap();
        if i == 0 {
            let mut changed = server.clone();
            Arc::make_mut(&mut changed.config)
                .config
                .simulation
                .timeout_ms += 1;
            let before = changed.metrics.simulation_started.load(Ordering::Relaxed);
            let (status, body) = post(&changed, &path, &json!({}), true).await;
            assert!(status.is_client_error());
            assert_eq!(body["error"], "QUOTE_EXECUTION_BINDING_MISMATCH");
            assert_eq!(
                changed.metrics.simulation_started.load(Ordering::Relaxed),
                before
            );
        }
        let chain = chain_options(&server).await;
        assert_eq!(
            chain["pools"][0]["execution"]["evmIndependentLocalSimulation"],
            true
        );
        let backend = server.evm_simulation_for(pancake_v3::CHAIN).unwrap();
        pancake_revm::worker_controls(&backend.prepared_request(
            &server.config,
            &selected,
            input.clone(),
        ));
        assert_eq!(
            post(&server, &path, &json!({}), false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, evidence) = post(&server, &path, &json!({}), true).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "worker error {:?} phase {:?}",
            evidence["error"],
            evidence["phase"]
        );
        assert_eq!(evidence["quoteId"], id);
        assert_eq!(evidence["planHash"], p["planHash"]);
        assert_eq!(evidence["apiPreparationHash"], hash_id);
        assert_eq!(
            evidence["rpcPreparationHash"],
            p["rpcPreparation"]["rpc_preparation_hash"]
        );
        assert_eq!(evidence["bindingHash"], p["bindingHash"]);
        assert_eq!(evidence["bundleHash"], hash(&bundle).unwrap());
        assert_eq!(evidence["workerHash"], digest);
        assert_eq!(evidence["verification"]["success"], true);
        assert!(evidence.get("sourceAccountProofs").is_none());
        assert_eq!(evidence["authority"], "PROVIDED_LOCAL_STATE");
        assert_eq!(evidence["verification"]["verified"], false);
        for flag in [
            "verified",
            "productionReady",
            "independentExecutionVerified",
        ] {
            assert_eq!(evidence[flag], false);
        }
        let prepared = &evidence["preparedExecution"];
        assert_eq!(
            prepared["preparation_hash"],
            p["component"]["preparation_hash"]
        );
        let wire = hex::decode(&p["unsignedTransaction"].as_str().unwrap()[2..]).unwrap();
        assert_eq!(
            prepared["unsigned_transaction_hash"],
            hex::encode(Sha256::digest(wire))
        );
        assert!(prepared["simulation"] == evidence["outcome"]);
        let out: xone_simulation::evm_fixture::SimulationOutcome =
            serde_json::from_value(evidence["outcome"].clone()).unwrap();
        assert!(out.matches_plan && !out.verified && out.signed_transaction_hash.is_none());
        assert_eq!(out.source_fixture_hash, hash(&bundle.fixture).unwrap());
        pancake_revm::compare(&out, row, p["quoteKind"] == "EXACT_OUT");
        rows.push(json!({"quote":case["quote"],"chain":chain,"prepared":p,
            "request":case["request"],"fees":case["fees"],"evidence":evidence}));

        let direction = if case["request"]["sellToken"] == pool.token0 {
            "forward"
        } else {
            "reverse"
        };
        invalidate(&server, rpc, case, direction).await;
        let (status, body) = post(&server, &path, &json!({}), true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "EVM_PREPARATION_UNKNOWN_OR_REPLACED");
        proven.push(prove_parent(api, rpc, case, row, bundle, &worker, i == 0).await);
    }
    assert_eq!(rows.len(), 4);
    let mut headers = Vec::new();
    let mut refreshed = Vec::new();
    let mut contexts = Vec::new();
    let mut discoveries = Vec::new();
    let mut prepared_codes = Vec::new();
    let mut rpc_only = Vec::new();
    for (i, case) in cases.iter().enumerate() {
        let (header, refresh, context, discovery, code, fileless) = pancake_header::check(
            api,
            snapshot.clone(),
            codes,
            case,
            &report["results"][i],
            &worker,
            key,
        )
        .await;
        headers.push(header);
        refreshed.push(refresh);
        contexts.push(context);
        discoveries.push(discovery);
        prepared_codes.push(code);
        rpc_only.push(fileless);
    }
    if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
        let path = Path::new(&dir).join("pancake-worker.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &rows).unwrap();
        let path = Path::new(&dir).join("pancake-proof.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &proven).unwrap();
        let path = Path::new(&dir).join("pancake-header.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &headers).unwrap();
        let path = Path::new(&dir).join("pancake-refresh.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &refreshed).unwrap();
        let path = Path::new(&dir).join("pancake-context.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &contexts).unwrap();
        let path = Path::new(&dir).join("pancake-discovery.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &discoveries).unwrap();
        let path = Path::new(&dir).join("pancake-code.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &prepared_codes).unwrap();
        let path = Path::new(&dir).join("pancake-rpc.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &rpc_only).unwrap();
    }
    eprintln!("Pancake checked 4 repeatable wallet reviews and rejected 40 controls including same-hash replacement and weaker replay");
    eprintln!("Pancake verified and reopened 4 review-bound registrations, rejecting 24 invalid or stale verification requests without journal writes");
    eprintln!("Pancake replayed 4 fresh quotes without a state file, rejecting 16 mode, authorization, proof and reorg controls before dispatch");
    eprintln!("Pancake rebuilt 4 empty templates from prepared code and rejected 24 code, proof, budget and isolation controls before dispatch");
    eprintln!("Pancake discovered storage from 4 code-only templates and rejected 24 discovery, proof, budget and isolation controls before dispatch");
    eprintln!("Pancake HTTP worker matched 4 Ganache executions, rejected 20 worker mutations, 2 mismatched anchors, 1 changed search policy, 4 unauthorized and 4 replaced preparations");
    eprintln!("Pancake verified 4 Ganache parent state roots and rejected 20 account, slot and reorg controls plus 2 proof budget overruns");
    eprintln!("Pancake bound 4 fresh quotes to independently hashed projected headers and rejected 24 header controls before dispatch");
    eprintln!("Pancake refreshed 4 stale private fixtures to the verified bundle hashes and rejected 28 refresh and isolation controls before dispatch");
    eprintln!("Pancake rebuilt 4 stale block templates from H and H+1, rejecting 32 context, budget and isolation controls before dispatch");
}

// The first replay used a synthetic root. Issue a fresh preparation through
// the normal handler, using the trie root from the mined transaction's parent.
// Only the root and the corresponding paths come from Ganache. The RPC block
// identity remains the controlled quote anchor and is not a verified header.
async fn prove_parent(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    case: &Value,
    row: &Value,
    mut bundle: LocalSimulationBundle,
    worker: &Path,
    check_budgets: bool,
) -> Value {
    let anchor = &mut bundle.fixture.state_anchor;
    let original = json!(anchor.state_root);
    let root = &row["source"]["stateRoot"];
    let proofs = &row["source"]["accounts"];
    assert_ne!(root, &original);
    anchor.state_root = Some(root.as_str().unwrap().into());
    let server = configured(api, &bundle, worker);
    let quote = &case["quote"];
    let id = quote["quoteId"].as_str().unwrap();
    let old = &case["prepared"];
    rpc.expect(quote, &old["binding"], Mode::Ready);
    rpc.source(root, proofs, false);
    let (status, prepared) = post(
        &server,
        &format!("/v1/quotes/{id}/prepare-evm"),
        &case["fees"],
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?}", prepared["error"]);
    assert_eq!(prepared["ready"], true);
    assert!(prepared["unsignedTransaction"] == old["unsignedTransaction"]);
    assert_eq!(prepared["bindingHash"], old["bindingHash"]);
    assert_ne!(prepared["preparationHash"], old["preparationHash"]);
    let digest = prepared["preparationHash"].as_str().unwrap();
    let path = format!("/v1/quotes/{id}/preparations/{digest}/simulate-evm");
    let request = json!({"checkPancakeSourceState":true});
    let fixture = &bundle.fixture;
    let accounts = fixture.accounts.len();
    let slots: usize = fixture.accounts.iter().map(|a| a.storage.len()).sum();
    assert_eq!(proofs.as_object().unwrap().len(), accounts);
    let sell = prepared["fundingObservation"]["sell_token"]
        .as_str()
        .unwrap();
    let owner = prepared["fundingObservation"]["caller"].as_str().unwrap();
    if check_budgets {
        // Use valid minimum limits. Forty-five accounts plus four header
        // calls exceed the call budget by one, before the first proof read.
        let mut large = bundle.clone();
        while large.fixture.accounts.len() < 45 {
            let index = large.fixture.accounts.len();
            large
                .fixture
                .accounts
                .push(xone_simulation::evm_fixture::FixtureAccount {
                    address: format!("0x{:040x}", 10_000 + index),
                    exists: false,
                    nonce: 0,
                    code: "0x".into(),
                    balance: xone_domain::Amount::zero(),
                    storage: vec![],
                });
        }
        let mut calls = configured(api, &large, worker);
        let mut bytes = server.clone();
        let mut padded = proofs.clone();
        // Each individual response fits. The sum exceeds 256 KiB.
        for proof in padded.as_object_mut().unwrap().values_mut() {
            proof["padding"] = json!("x".repeat(64 * 1024));
            assert!(serde_json::to_vec(proof).unwrap().len() < 256 * 1024);
        }
        for (limited, expected) in [
            (&mut calls, "EVM_RPC_CALL_BUDGET"),
            (&mut bytes, "EVM_RPC_RESPONSE_BUDGET"),
        ] {
            let config = &mut Arc::make_mut(&mut limited.config).config;
            let policy = config.api.pancake_v3_preparation.as_mut().unwrap();
            if expected == "EVM_RPC_CALL_BUDGET" {
                policy.max_calls = 48;
            } else {
                policy.max_response_bytes = 256 * 1024;
            }
            config.validate("dex-router").unwrap();
            rpc.source(root, &padded, false);
            let before = limited.metrics.simulation_started.load(Ordering::Relaxed);
            let (status, response) = post(limited, &path, &request, true).await;
            assert!(!status.is_success());
            assert_eq!(response["error"], expected);
            assert_eq!(
                limited.metrics.simulation_started.load(Ordering::Relaxed),
                before
            );
            if expected == "EVM_RPC_CALL_BUDGET" {
                assert_eq!(rpc.proof_reads(), 0);
            } else {
                assert!((2..accounts).contains(&rpc.proof_reads()));
            }
        }
    }
    // Change just one part of a genuine proof at a time. A moved head is
    // injected only on the final header read, after all paths were served.
    for fault in [
        "balance",
        "account path",
        "missing slot",
        "storage path",
        "reorg",
    ] {
        let mut bad = proofs.clone();
        match fault {
            "balance" => bad[owner]["balance"] = json!("0x0"),
            "account path" => bad[owner]["accountProof"][0] = json!("0xc0"),
            "missing slot" => {
                bad[sell]["storageProof"]
                    .as_array_mut()
                    .unwrap()
                    .pop()
                    .unwrap();
            }
            "storage path" => bad[sell]["storageProof"][0]["proof"][0] = json!("0xc0"),
            "reorg" => (),
            _ => unreachable!(),
        }
        let reorg = fault == "reorg";
        rpc.source(root, &bad, reorg);
        let before = server.metrics.simulation_started.load(Ordering::Relaxed);
        let (status, response) = post(&server, &path, &request, true).await;
        assert!(!status.is_success(), "{fault}");
        assert_eq!(
            server.metrics.simulation_started.load(Ordering::Relaxed),
            before
        );
        let expected = if reorg {
            "EVM_NODE_RECEIPT_REORGED"
        } else {
            "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH"
        };
        assert_eq!(response["error"], expected, "{fault}");
        assert!(rpc.proof_reads() > 0);
        if reorg {
            assert_eq!(rpc.proof_reads(), accounts);
        }
    }
    rpc.source(root, proofs, false);
    let (status, evidence) = post(&server, &path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(rpc.proof_reads(), accounts);
    assert_eq!(
        evidence["sourceAccountProofs"],
        json!({
            "scope":"FIXTURE_ACCOUNTS_AND_STORAGE","authority":"RPC_OBSERVED_HEADER_STATE_ROOT",
            "headerHashVerified":false,"blockHash":fixture.state_anchor.block_hash,
            "stateRoot":root,"accounts":accounts,"storageSlots":slots
        })
    );
    assert_eq!(evidence["apiPreparationHash"], digest);
    assert_eq!(evidence["workerHash"], executable_sha256(worker).unwrap());
    assert_eq!(evidence["bundleHash"], hash(&bundle).unwrap());
    assert_eq!(evidence["verified"], false);
    assert_eq!(evidence["productionReady"], false);
    assert_eq!(evidence["independentExecutionVerified"], false);
    let out = serde_json::from_value(evidence["outcome"].clone()).unwrap();
    pancake_revm::compare(&out, row, quote["kind"] == "EXACT_OUT");
    rpc.source(&original, &Value::Null, false);
    json!({"quote":quote, "chain":chain_options(&server).await, "prepared":prepared,
        "request":case["request"], "fees":case["fees"], "evidence":evidence})
}
