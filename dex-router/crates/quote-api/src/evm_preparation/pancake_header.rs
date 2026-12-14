//! A fresh quote per Ganache parent, anchored to the independently encoded
//! header from the Node harness. No signed bytes are reused on the new branch.
use super::*;
use xone_simulation::evm_fixture::SimulationOutcome;

#[path = "pancake_context.rs"]
mod pancake_context;
#[path = "pancake_fileless.rs"]
mod pancake_fileless;

pub(super) async fn check(
    original: &Api,
    mut snapshot: Snapshot,
    codes: &pancake_rpc::Codes,
    case: &Value,
    row: &Value,
    worker: &Path,
    key: &secp256k1::SecretKey,
) -> (Value, Value, Value, Value, Value, Value) {
    let source = &row["source"];
    let header = &source["header"];
    let hash_id = header["hash"].as_str().unwrap();
    assert_ne!(hash_id, snapshot.reference.block.hash);
    snapshot.reference.block.hash = hash_id.into();
    let base_fee =
        u64::from_str_radix(&header["baseFeePerGas"].as_str().unwrap()[2..], 16).unwrap();
    let rpc = pancake_rpc::serve(
        &snapshot.pools[0],
        &snapshot.reference,
        codes.clone(),
        base_fee,
    )
    .await;
    rpc.source(&source["stateRoot"], &source["accounts"], false);
    rpc.headers(header, None);
    let mut config = (*original.config).clone();
    config.config.chains[0].rpc_urls = vec![rpc.url.clone()];
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let tokens = &api
        .config
        .config
        .api
        .pancake_v3_preparation
        .as_ref()
        .unwrap()
        .token_code_sha256;
    let chain = chain_options(&api).await;
    let router = &chain["pools"][0]["execution"]["evmRouter"];
    let (quote, binding) = bound_quote(&api, &case["request"], tokens, router).await;
    assert_ne!(quote["quoteId"], case["quote"]["quoteId"]);
    assert_eq!(quote["snapshotRef"]["block"]["hash"], hash_id);
    assert_eq!(quote["consumedIn"], row["spent"]);
    assert_eq!(quote["grossBuyAmount"], row["received"]);
    let id = quote["quoteId"].as_str().unwrap();
    rpc.expect(&quote, &binding, Mode::Ready);
    let (status, prepared) = post(
        &api,
        &format!("/v1/quotes/{id}/prepare-evm"),
        &case["fees"],
        true,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{:?}", prepared["error"]);
    assert_eq!(prepared["ready"], true);
    assert_eq!(prepared["snapshotRef"]["block"]["hash"], hash_id);
    let selected = preparation::select(&api, id).unwrap();
    let input = selected.prepared().unwrap().worker_input();
    let mut bundle: LocalSimulationBundle = serde_json::from_value(json!({
        "schema_version":1, "fixture":row["fixture"], "executor":pancake_v3::executor(),
        "transaction_context":input.transaction_context()
    }))
    .unwrap();
    let fixture = &mut bundle.fixture;
    fixture.state_anchor.block_hash = hash_id.into();
    fixture.state_anchor.state_root = Some(source["stateRoot"].as_str().unwrap().into());
    fixture.execution_environment.parent_hash = hash_id.into();
    assert_eq!(
        fixture.block_hashes[0].number,
        fixture.state_anchor.block_number
    );
    fixture.block_hashes[0].hash = hash_id.into();
    let accounts = fixture.accounts.len();
    let slots: usize = fixture.accounts.iter().map(|a| a.storage.len()).sum();
    let server = configured(&api, &bundle, worker);
    let digest = prepared["preparationHash"].as_str().unwrap();
    let path = format!("/v1/quotes/{id}/preparations/{digest}/simulate-evm");
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true});
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    for fault in [
        "state omitted",
        "hash",
        "parentHash",
        "stateRoot",
        "extraData",
        "re-read",
    ] {
        let mut first = header.clone();
        let mut second = None;
        let mut body = request.clone();
        let expected = match fault {
            "state omitted" => {
                body = json!({"checkPancakeSourceHeader":true});
                "INVALID_SIMULATION_REQUEST"
            }
            "re-read" => {
                // Keep the advertised hash and root identical. A field-level
                // comparison of just the anchor would miss this substitution.
                let mut changed = header.clone();
                changed["extraData"] = json!(format!("0x{}", "cd".repeat(97)));
                second = Some(changed);
                "EVM_NODE_RECEIPT_REORGED"
            }
            _ => {
                first[fault] = if fault == "extraData" {
                    json!(format!("0x{}", "ef".repeat(97)))
                } else {
                    json!(format!("0x{:064x}", 919))
                };
                "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH"
            }
        };
        rpc.headers(&first, second);
        let (status, response) = post(&server, &path, &body, true).await;
        assert!(!status.is_success(), "{fault}");
        assert_eq!(response["error"], expected, "{fault}");
        assert_eq!(
            rpc.proof_reads(),
            if fault == "re-read" { accounts } else { 0 }
        );
        assert_eq!(
            server.metrics.simulation_started.load(Ordering::Relaxed),
            before
        );
    }
    rpc.headers(header, None);
    let (status, evidence) = post(&server, &path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(rpc.proof_reads(), accounts);
    assert_eq!(
        evidence["sourceAccountProofs"],
        json!({
            "scope":"FIXTURE_ACCOUNTS_AND_STORAGE","authority":"HASH_VERIFIED_HEADER_STATE_ROOT",
            "headerHashVerified":true,"blockHash":hash_id,"stateRoot":source["stateRoot"],
            "accounts":accounts,"storageSlots":slots
        })
    );
    assert_eq!(evidence["apiPreparationHash"], digest);
    assert_eq!(evidence["workerHash"], executable_sha256(worker).unwrap());
    assert_eq!(evidence["bundleHash"], hash(&bundle).unwrap());
    for flag in [
        "verified",
        "productionReady",
        "independentExecutionVerified",
    ] {
        assert_eq!(evidence[flag], false);
    }
    let out: SimulationOutcome = serde_json::from_value(evidence["outcome"].clone()).unwrap();
    assert!(out.matches_plan && !out.verified && out.signed_transaction_hash.is_none());
    pancake_revm::compare_settlement(&out, row, quote["kind"] == "EXACT_OUT");
    check_fees(&out, row, &case["prepared"], &prepared);
    let verified = json!({"quote":quote, "chain":chain_options(&server).await, "prepared":prepared,
        "request":case["request"], "fees":case["fees"], "evidence":evidence});
    let refreshed =
        check_refresh(&api, &rpc, &verified, &path, source, bundle.clone(), worker).await;
    let (context, discovery, code) =
        pancake_context::check(&api, &rpc, &refreshed, &path, source, bundle, worker, key).await;
    let fileless =
        pancake_fileless::check(&api, &rpc, snapshot, case, row, &code, worker, key).await;
    (verified, refreshed, context, discovery, code, fileless)
}

// Keep the quote and execution block fixed, but deliberately supply stale
// values for the template. Only verified proof values may reach the worker.
async fn check_refresh(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    verified: &Value,
    path: &str,
    source: &Value,
    mut stale: LocalSimulationBundle,
    worker: &Path,
) -> Value {
    let funding = &verified["prepared"]["fundingObservation"];
    let owner = funding["caller"].as_str().unwrap();
    let sell = funding["sell_token"].as_str().unwrap();
    let fixture = &mut stale.fixture;
    fixture.state_anchor.state_root = Some(format!("0x{:064x}", 919));
    let caller = fixture
        .accounts
        .iter_mut()
        .find(|a| a.address == owner)
        .unwrap();
    caller.nonce += 1;
    stale.transaction_context.nonce = caller.nonce;
    assert_ne!(caller.balance, xone_domain::Amount::zero());
    caller.balance = xone_domain::Amount::zero();
    let index = fixture
        .accounts
        .iter()
        .position(|a| a.address == sell)
        .unwrap();
    let zero = format!("0x{:064x}", 0);
    let token = &mut fixture.accounts[index];
    assert!(token.storage.iter().any(|s| s.value != zero));
    for entry in &mut token.storage {
        entry.value.clone_from(&zero);
    }
    let server = configured(api, &stale, worker);
    let expected = &verified["evidence"];
    assert_ne!(
        hash(&stale).unwrap(),
        expected["bundleHash"].as_str().unwrap()
    );
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true,
        "refreshPancakeSourceState":true});
    let root = &source["stateRoot"];
    let proofs = &source["accounts"];
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    for fault in [
        "checkPancakeSourceState",
        "checkPancakeSourceHeader",
        "account proof",
        "storage proof",
        "code",
        "reorg",
    ] {
        let mut body = request.clone();
        let mut bad = proofs.clone();
        let mut target = server.clone();
        let mismatch = "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH";
        let error = match fault {
            "checkPancakeSourceState" | "checkPancakeSourceHeader" => {
                body.as_object_mut().unwrap().remove(fault);
                "INVALID_SIMULATION_REQUEST"
            }
            "account proof" => {
                bad[owner]["accountProof"][0] = json!("0xc0");
                mismatch
            }
            "storage proof" => {
                bad[sell]["storageProof"][0]["proof"][0] = json!("0xc0");
                mismatch
            }
            "code" => {
                let mut changed = stale.clone();
                changed.fixture.accounts[index].code = "0x60005000".into();
                target = configured(api, &changed, worker);
                mismatch
            }
            "reorg" => "EVM_NODE_RECEIPT_REORGED",
            _ => unreachable!(),
        };
        rpc.source(root, &bad, fault == "reorg");
        let (status, response) = post(&target, path, &body, true).await;
        assert!(!status.is_success(), "{fault}");
        assert_eq!(response["error"], error, "{fault}");
        assert_eq!(
            rpc.proof_reads() == 0,
            error == "INVALID_SIMULATION_REQUEST"
        );
        assert_eq!(
            target.metrics.simulation_started.load(Ordering::Relaxed),
            before
        );
    }
    rpc.source(root, proofs, false);
    let (status, evidence) = post(&server, path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(rpc.proof_reads(), stale.fixture.accounts.len());
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    let mut proof = expected["sourceAccountProofs"].clone();
    proof["refreshed"] = true.into();
    assert_eq!(evidence["sourceAccountProofs"], proof);
    for field in [
        "bundleHash",
        "workerHash",
        "apiPreparationHash",
        "rpcPreparationHash",
        "bindingHash",
        "outcome",
        "preparedExecution",
        "verified",
        "productionReady",
        "independentExecutionVerified",
    ] {
        assert!(evidence[field] == expected[field], "{field}");
    }

    // A successful refresh must not replace the configured shared fixture.
    let template = server.local_simulation.as_ref().unwrap().fixture();
    assert_eq!(hash(template).unwrap(), hash(&stale.fixture).unwrap());
    let verify_only = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true});
    let (status, response) = post(&server, path, &verify_only, true).await;
    assert!(!status.is_success());
    assert_eq!(response["error"], "SIMULATION_ANCHOR_MISMATCH");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    let mut refreshed = verified.clone();
    refreshed["evidence"] = evidence;
    refreshed
}

// A new quote may change only the deadline word. Under Shanghai each nonzero
// byte instead of zero adds 12 intrinsic gas, including inside this word.
fn check_fees(out: &SimulationOutcome, row: &Value, old: &Value, new: &Value) {
    let data = |p: &Value| hex::decode(&p["transaction"]["data"].as_str().unwrap()[2..]).unwrap();
    let (a, b) = (data(old), data(new));
    let deadline = 4 + 4 * 32;
    assert!(a[..deadline] == b[..deadline] && a[deadline + 32..] == b[deadline + 32..]);
    let cost = |bytes: &[u8]| 12 * bytes.iter().filter(|&&byte| byte != 0).count() as u64;
    let decimal = |v: &Value| v.as_str().unwrap().parse::<u64>().unwrap();
    let gas = decimal(&row["gasUsed"]) + cost(&b) - cost(&a);
    let price = &row["mined"]["receipt"]["effectiveGasPrice"];
    let fee = gas * u64::from_str_radix(&price.as_str().unwrap()[2..], 16).unwrap();
    let remaining = decimal(&row["mined"]["before"]["native"]) - fee;
    assert_eq!(out.execution.gas_used.to_string(), gas.to_string());
    let fees = out.native_fees.as_ref().unwrap();
    assert_eq!(json!(fees.execution_fee), fee.to_string());
    assert_eq!(json!(fees.caller_after), remaining.to_string());
}
