use super::*;
use axum::{body::to_bytes, http::Request as HttpRequest};
use tower::ServiceExt;
use xone_domain::{scope_hash, v3};
#[path = "../../tests/support/prepared_signing.rs"]
mod prepared_signing;

#[path = "pancake_observation.rs"]
mod pancake_observation;
#[path = "pancake_revm.rs"]
mod pancake_revm;
#[path = "pancake_rpc.rs"]
mod pancake_rpc;
#[path = "pancake_worker.rs"]
mod pancake_worker;
use pancake_rpc::Mode;

async fn post(api: &Api, uri: &str, payload: &Value, authorized: bool) -> (StatusCode, Value) {
    let mut request = HttpRequest::post(uri).header("content-type", "application/json");
    if authorized {
        request = request.header("authorization", format!("Bearer {}", api.config.token));
    }
    let response = api
        .handler()
        .oneshot(
            request
                .body(axum::body::Body::from(payload.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let json =
        serde_json::from_slice(&to_bytes(response.into_body(), 2 << 20).await.unwrap()).unwrap();
    (status, json)
}

#[test]
fn pancake_native_router_balance_error_maps_to_unprocessable() {
    assert_eq!(
        failure(err("EVM_PANCAKE_V3_ROUTER_NATIVE_BALANCE")).status,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn pancake_router_binds_both_single_directions() {
    pancake_preparations(false).await;
}

#[tokio::test]
#[ignore = "requires the local Pancake pool artifact and isolated Node EVM"]
async fn pancake_prepared_signed_vm() {
    pancake_preparations(true).await;
}

// Only pass the disposable transactions to the in-tree isolated VM over a
// pipe. Never print child diagnostics or the RPC transaction bytes on error.
fn run_vm(input: &Value) -> Value {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../integration/tools/acceptance/pancake_prepared_vm.cjs");
    let mut child = Command::new("node")
        .arg(script)
        .env_remove("NODE_OPTIONS")
        .env_remove("NODE_PATH")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let written = child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(input).unwrap());
    let output = child.wait_with_output().unwrap();
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let message = stderr
            .lines()
            .find_map(|line| line.strip_prefix("Pancake VM failed at "))
            .unwrap_or("unknown stage");
        let mut parts = message.split(" pancake");
        let stage = parts
            .next()
            .filter(|s| s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphabetic() || b == b' '))
            .unwrap_or("unknown stage");
        let lines: Vec<_> = parts
            .take(4)
            .filter_map(|part| {
                let (file, location) = part.split_once(':')?;
                let source = match file {
                    "_prepared_vm.cjs" => "VM",
                    "-wallet-vm.mjs" => "wallet",
                    _ => return None,
                };
                Some((source, location.split_once(':')?.0.parse::<u16>().ok()?))
            })
            .collect();
        panic!("Pancake VM failed at {stage}, lines {lines:?}");
    }
    written.unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

fn check_vm_report(report: &Value, cases: &[Value], pool: &Pool) {
    // Only canonical decimal numbers from these small, fixed-size fixtures
    // may reach the test log. Do not echo an unexpected child response.
    let number = |value: &Value| {
        let text = value.as_str().unwrap();
        assert!(text.len() <= 20);
        let n = text.parse::<u64>().unwrap();
        assert!(text == n.to_string());
        n
    };
    assert!(report["passed"] == true && report["success"] == 4 && report["reverted"] == 4);
    assert!(report["wallet"] == json!({"signed":4,"rejected":24}));
    let results = report["results"].as_array().unwrap();
    assert_eq!(results.len(), cases.len());
    for (row, case) in results.iter().zip(cases) {
        let q = &case["quote"];
        let p = &case["prepared"];
        let forward = p["fundingObservation"]["sell_token"] == pool.token0;
        assert!(row["transactionHash"] == case["transactionHash"]);
        assert!(row["kind"] == q["kind"] && row["zeroForOne"] == forward);
        let spent = number(&row["spent"]);
        let received = number(&row["received"]);
        let remaining = number(&row["remaining"]);
        assert_eq!(spent, number(&q["consumedIn"]));
        assert_eq!(received, number(&q["grossBuyAmount"]));
        assert_eq!(spent.checked_add(remaining), Some(number(&p["inputLimit"])));
        let gas_used = number(&row["gasUsed"]);
        let revert_gas = number(&row["revertGasUsed"]);
        for (gas, fee) in [(gas_used, "fee"), (revert_gas, "revertFee")] {
            assert!(gas > 0 && gas <= number(&p["feeContext"]["gas_limit"]));
            assert!((1..=number(&p["maxNetworkFee"])).contains(&number(&row[fee])));
        }
        let kind = if q["kind"] == "EXACT_IN" {
            "ExactIn"
        } else {
            "ExactOut"
        };
        let direction = if forward { "forward" } else { "reverse" };
        eprintln!("Pancake VM {kind} {direction} spent={spent} received={received} remaining={remaining} gasUsed={gas_used} revertGasUsed={revert_gas}");
    }
}

async fn bound_quote(
    api: &Api,
    request: &Value,
    tokens: &BTreeMap<String, String>,
    router: &Value,
) -> (Value, Value) {
    let (quote, binding) = if request["kind"] == "EXACT_OUT" {
        let q = api
            .quote_exact_out(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        let cache = api.exact_out_cache.lock().unwrap();
        let c = &cache[q["quoteId"].as_str().unwrap()];
        let bound = pancake_v3::bind_exact_out(&c.plan, &c.view.pools, tokens).unwrap();
        assert_eq!(q["maxSellAmount"], json!(bound.required_input()));
        assert!(bound.transaction().data.starts_with("0xdb3e2198"));
        (q, bound.public_binding().unwrap())
    } else {
        let q = api
            .quote(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        let cache = api.cache.lock().unwrap();
        let c = &cache[q["quoteId"].as_str().unwrap()];
        let bound = pancake_v3::bind_exact_in(&c.plan, &c.view.pools, tokens).unwrap();
        assert_eq!(q["sellAmount"], json!(bound.required_input()));
        assert!(bound.transaction().data.starts_with("0x414bf389"));
        (q, bound.public_binding().unwrap())
    };
    let mut body = binding.clone();
    body["binding_hash"] = "".into();
    assert_eq!(binding["binding_hash"], hash(&body).unwrap());
    assert_eq!(binding["executor"], router["executor"]);
    assert_eq!(binding["pool_state_hash"], router["pancakePoolHash"]);
    (quote, binding)
}

// A controlled no-LM execution profile, not a claim about a deployed pool.
// Keep the original tick ledger and amounts, derive its CREATE2 address using
// the BSC deployer, and initialize fee/oracle accumulators at the test block.
async fn pancake_preparations(with_vm: bool) {
    let worker = std::env::var_os("XONE_PANCAKE_WORKER").filter(|_| with_vm);
    let vectors: Value =
        serde_json::from_str(include_str!("../../../../test/contracts/v3-exact-out.json")).unwrap();
    let case = vectors["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["protocol"] == pancake_v3::PROFILE && row["passed"] == true)
        .unwrap();
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    pool.chain_key = pancake_v3::CHAIN.into();
    pool.pool_id = "0x09e5bb45850ceb9a86cb85a1eccce6c36a697f31".into();
    let ts = case["block"]["timestamp_ms"].as_u64().unwrap();
    let state = pool.v3.as_mut().unwrap();
    state.factory = v3::PANCAKE_V3_BSC_FACTORY.into();
    state.factory_code_sha256 = v3::PANCAKE_V3_BSC_FACTORY_SHA256.into();
    state.swap_fees = Some(
        serde_json::from_value(json!({
            "fee_growth_global0_x128":"0","fee_growth_global1_x128":"0",
            "protocol_fees0":"0","protocol_fees1":"0",
            "ticks":state.ticks.iter().map(|t|json!({"tick":t.tick,
                "fee_growth_outside0_x128":"0","fee_growth_outside1_x128":"0"})).collect::<Vec<_>>()
        }))
        .unwrap(),
    );
    state.oracle = Some(
        serde_json::from_value(json!({
            "bank_unix_timestamp":ts/1000,"observation_index":0,
            "observation_cardinality":1,"observation_cardinality_next":1,
            "latest_observation":{"block_timestamp":ts/1000,"tick_cumulative":"0",
                "seconds_per_liquidity_cumulative_x128":"0"},
            "ticks":state.ticks.iter().map(|t|json!({"tick":t.tick,
                "tick_cumulative_outside":"0","seconds_per_liquidity_outside_x128":"0",
                "seconds_outside":0})).collect::<Vec<_>>()
        }))
        .unwrap(),
    );
    let mut cases = Vec::new();
    let mut selections = Vec::new();
    let mut registrations = with_vm.then(pancake_observation::Registrations::new);
    // Resolve the code before constructing the snapshot or starting a quote.
    let (codes, base_fee) = if with_vm {
        let runtime = run_vm(&json!({"pool":pool,"timestamp":ts/1000}));
        (serde_json::from_value(runtime).unwrap(), 7)
    } else {
        (pancake_rpc::Codes::synthetic(), 1)
    };
    let tokens = codes.bind(&mut pool);
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = pancake_v3::CHAIN.into();
    snapshot.reference.block.timestamp_ms = ts;
    snapshot.reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
    snapshot.pools = vec![pool.clone()];
    snapshot.reference.scope_hash = scope_hash(&snapshot.pools).unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "pancake-controlled-preparation-test".into();
    config.config.routing.max_state_age_ms = 315360000000;
    if worker.is_some() {
        // Keep the actual preparations alive across the Ganache subprocess
        // and the four independently supervised simulation subprocesses.
        config.config.routing.quote_ttl_ms = 180_000;
        // Candidate fee timeouts participate in searchPolicyHash even for FAST.
        config.config.simulation.timeout_ms = 20_000;
    }
    if with_vm {
        // This fixture runs all receipt controls in one rate window.
        config.config.api.requests_per_minute = 480;
    }
    config.config.chains[0].key = pancake_v3::CHAIN.into();
    config.config.chains[0].genesis_hash = pancake_v3::GENESIS.into();
    let rpc = pancake_rpc::serve(&pool, &snapshot.reference, codes.clone(), base_fee).await;
    let reference = snapshot.reference.clone();
    config.config.chains[0].rpc_urls = vec![rpc.url.clone()];
    config.config.api.pancake_v3_preparation = Some(xone_config::PancakeV3PreparationConfig {
        token_code_sha256: tokens.clone(),
        timeout_ms: 5000,
        max_calls: 64,
        max_response_bytes: 1 << 20,
    });
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let chain = &pancake_worker::chain_options(&api).await;
    let router = &chain["pools"][0]["execution"]["evmRouter"];
    assert_eq!(router["pancakePoolHash"], hash(&pool).unwrap());
    let (key, caller) = prepared_signing::identity();
    let fees = json!({"gas_limit":"500000","max_fee_per_gas":"3000000000",
        "max_priority_fee_per_gas":"1000000000","max_network_fee":"1500000000000000"});
    for (sell, buy, direction) in [
        (&pool.token0, &pool.token1, "forward"),
        (&pool.token1, &pool.token0, "reverse"),
    ] {
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":pancake_v3::CHAIN, "caller":caller, "recipient":format!("0x{:040x}",52),
                "slippageBps":50,"verification":"FAST","constraints":{"maxHops":1},
                "sellToken":sell,"buyToken":buy
            });
            let name = if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = "10000".into();
                request["maxSellAmount"] = "20000".into();
                "pancake-exact-out"
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = "10000".into();
                "pancake-exact-in"
            };
            // A different recipient gives each independent failure injection
            // a fresh cache key without changing the normal quote lifetime.
            for (index, (mode, error)) in [
                (Mode::ControlError, "EVM_RPC_METHOD_FAILED"),
                (Mode::Lm, "PANCAKE_LM_POOL_UNSUPPORTED"),
                (Mode::Mismatch, "EVM_PANCAKE_V3_SETTLEMENT_MISMATCH"),
                (Mode::NonceChanged, "PREPARATION_EVM_NONCE_CHANGED"),
            ]
            .into_iter()
            .enumerate()
            {
                let mut control = request.clone();
                control["recipient"] = format!("0x{:040x}", 53 + index).into();
                let (quote, binding) = bound_quote(&api, &control, &tokens, router).await;
                let id = quote["quoteId"].as_str().unwrap();
                let prepare = format!("/v1/quotes/{id}/prepare-evm");
                rpc.expect(&quote, &binding, mode);
                let (status, rejected) = post(&api, &prepare, &fees, true).await;
                assert_eq!(rejected["error"], error);
                assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
                assert!(rejected.get("unsignedTransaction").is_none());
            }
            // Only the signing flow and the subsequent invalidation must use
            // one and the same preparation and quote.
            let (quote, binding) = bound_quote(&api, &request, &tokens, router).await;
            let id = quote["quoteId"].as_str().unwrap();
            let prepare = format!("/v1/quotes/{id}/prepare-evm");
            rpc.expect(&quote, &binding, Mode::Ready);
            let before = rpc.swap_calls();
            let (status, p) = post(&api, &prepare, &fees, true).await;
            assert_eq!(status, StatusCode::OK, "{:?}", p["error"]);
            assert_eq!(rpc.swap_calls(), before + 1);
            assert_eq!(p["ready"], true);
            assert_eq!(p["binding"], binding);
            assert_eq!(
                p["rpcPreparation"]["rpc_observation"]["sameCalldataReturnChecked"],
                true
            );
            assert_eq!(p["transaction"]["data"], binding["transaction"]["data"]);
            assert_eq!(p["productionReady"], false);
            let selected = preparation::select(&api, id).unwrap();
            assert!(selected.prepared().unwrap().worker_input().component == p["component"]);
            let digest = p["preparationHash"].as_str().unwrap();
            let path = format!("/v1/quotes/{id}/preparations/{digest}/verify-evm");
            let signed = prepared_signing::signed_request(&p, &key);
            assert_eq!(
                post(&api, &path, &signed, false).await.0,
                StatusCode::UNAUTHORIZED
            );
            let (status, verified) = post(&api, &path, &signed, true).await;
            assert_eq!(status, StatusCode::OK, "{:?}", verified["error"]);
            assert_eq!(
                verified,
                json!({"quoteId":id,"preparationHash":digest,
            "transactionHash":signed["transactionHash"],"signer":caller,
            "signatureVerified":true,"templateMatched":true,"submitted":false,"productionReady":false})
            );
            let case = json!({
                "quote":quote, "prepared":p, "recipient":request["recipient"],
                "chain":chain, "request":request, "fees":fees,
                "signedTransaction":signed["signedTransaction"],
                "transactionHash":verified["transactionHash"]
            });
            if let Some(registrations) = registrations.as_mut() {
                registrations
                    .register(&api, &rpc, &path, &signed, &verified, &case)
                    .await;
                // Keep the original Rust plan and view outside the Node round trip.
                selections.push(selected);
            }
            if worker.is_none() {
                invalidate(&api, &rpc, &case, direction).await;
            }
            cases.push(case);
            if direction != "forward" {
                continue;
            }
            if let Some(dir) = std::env::var_os("XONE_API_EVM_PREPARATION_DIR") {
                let file = std::fs::File::create_new(
                    std::path::PathBuf::from(dir).join(format!("{name}.json")),
                )
                .unwrap();
                serde_json::to_writer(
                    file,
                    &json!({"quote":quote,"binding":binding,"request":request,
                "chain":chain,"caller":caller}),
                )
                .unwrap();
            }
        }
    }
    if let Some(registrations) = registrations {
        assert_eq!(cases.len(), 4);
        let report = run_vm(&json!({"pool":pool,"timestamp":ts/1000,"cases":cases,
            "wallet":true,"proofs":worker.is_some()}));
        check_vm_report(&report, &cases, &pool);
        pancake_revm::check(&selections, &tokens, &cases, &report);
        if let Some(path) = worker {
            pancake_worker::check(
                &api,
                &rpc,
                &cases,
                &report,
                &snapshot,
                &codes,
                std::path::Path::new(&path),
                &key,
            )
            .await;
        }
        eprintln!("Pancake prepared VM passed 4 signed swaps and 4 allowance reverts");
        eprintln!("Pancake wallet preflight accepted 4 signatures and rejected 24 state changes");
        // Receipt lookup must work independently of the quote and preparation.
        api.cache.lock().unwrap().clear();
        api.exact_out_cache.lock().unwrap().clear();
        let witness = pancake_rpc::serve(&pool, &reference, codes, base_fee).await;
        pancake_observation::check(&api, &rpc, &witness, &pool, &report, &cases, registrations)
            .await;
    }
}

async fn invalidate(api: &Api, rpc: &pancake_rpc::Rpc, case: &Value, direction: &str) {
    let quote = &case["quote"];
    let p = &case["prepared"];
    let id = quote["quoteId"].as_str().unwrap();
    let digest = p["preparationHash"].as_str().unwrap();
    let prepare = format!("/v1/quotes/{id}/prepare-evm");
    let path = format!("/v1/quotes/{id}/preparations/{digest}/verify-evm");
    let signed = json!({"signedTransaction":case["signedTransaction"],"transactionHash":case["transactionHash"]});
    rpc.expect(quote, &p["binding"], Mode::Allowance);
    let before = rpc.swap_calls();
    let (status, blocked) = post(api, &prepare, &case["fees"], true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", blocked["error"]);
    assert_eq!(blocked["ready"], false);
    assert_eq!(blocked["blockers"], json!(["EVM_APPROVAL_REQUIRED"]));
    assert_eq!(
        blocked["rpcPreparation"]["rpc_observation"]["sameCalldataReturnChecked"],
        false
    );
    assert!(blocked["unsignedTransaction"].is_null() && blocked["transaction"].is_null());
    assert_eq!(rpc.swap_calls(), before);
    let (status, expired) = post(api, &path, &signed, true).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(expired["error"], "EVM_PREPARATION_UNKNOWN_OR_REPLACED");
    if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
        let kind = if quote["kind"] == "EXACT_OUT" {
            "out"
        } else {
            "in"
        };
        for (state, prepared) in [("ready", p), ("allowance", &blocked)] {
            let file = std::fs::File::create_new(
                std::path::PathBuf::from(&dir)
                    .join(format!("pancake-{kind}-{direction}-{state}.json")),
            )
            .unwrap();
            serde_json::to_writer(file,&json!({"quote":quote,"request":case["request"],"chain":case["chain"],"fees":case["fees"],"prepared":prepared})).unwrap();
        }
    }
}
