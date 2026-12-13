//! Exercise the prepared endpoint with the same approved quote and preparation
//! that supplied the wallet's transaction. Only the local simulation bundle
//! changes between the four controlled Ganache banks.
use super::*;
use sha2::{Digest, Sha256};
use std::path::Path;
use xone_simulation::worker::{executable_sha256, LocalSimulationBundle};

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
    pool: &Pool,
    worker: &Path,
) {
    let worker = worker.canonicalize().unwrap();
    let digest = executable_sha256(&worker).unwrap();
    let mut rows = Vec::new();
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
    }
    assert_eq!(rows.len(), 4);
    if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
        let path = Path::new(&dir).join("pancake-worker.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &rows).unwrap();
    }
    eprintln!("Pancake HTTP worker matched 4 Ganache executions, rejected 20 worker mutations, 2 mismatched anchors, 1 changed search policy, 4 unauthorized and 4 replaced preparations");
}
