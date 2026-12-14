//! Rebuild the execution environment from H and H+1 using only a stale
//! read-set template. The independent header encoder lives in the VM harness.
use super::*;
use crate::execution_receipts::Journal;
use std::sync::Mutex;
use xone_simulation::evm_fixture::{FixtureAccount, FixtureBlockHash};

#[path = "pancake_code.rs"]
mod pancake_code;
#[path = "pancake_discovery.rs"]
mod pancake_discovery;

pub(super) async fn check(
    api: &Api,
    rpc: &pancake_rpc::Rpc,
    refreshed: &Value,
    path: &str,
    source: &Value,
    mut expected: LocalSimulationBundle,
    worker: &Path,
    key: &secp256k1::SecretKey,
) -> (Value, Value, Value) {
    let child = &source["child"];
    let mut stale = expected.clone();
    let env = &mut expected.fixture.execution_environment;
    env.block_hash = child["hash"].as_str().unwrap().into();
    env.prevrandao = format!("0x{:064x}", 250);
    assert_eq!(child["parentHash"], env.parent_hash);
    assert_eq!(child["mixHash"], env.prevrandao);
    let accounts = expected.fixture.accounts.len();

    let template = &mut stale.fixture;
    let anchor = &mut template.state_anchor;
    let execution = &mut template.execution_environment;
    anchor.block_number -= 2;
    anchor.timestamp -= 3;
    anchor.block_hash = format!("0x{:064x}", 910);
    anchor.parent_hash = format!("0x{:064x}", 909);
    anchor.state_root = Some(format!("0x{:064x}", 908));
    anchor.base_fee_per_gas = Some(xone_domain::Amount::zero());
    execution.block_number = anchor.block_number + 1;
    execution.block_hash = format!("0x{:064x}", 911);
    execution.parent_hash = anchor.block_hash.clone();
    execution.timestamp = anchor.timestamp + 1;
    execution.gas_limit -= 1;
    execution.base_fee = xone_domain::Amount::zero();
    // Only H's hash belongs in the rebuilt image, never the stale history.
    template.block_hashes = vec![
        FixtureBlockHash {
            number: anchor.block_number,
            hash: anchor.block_hash.clone(),
        },
        FixtureBlockHash {
            number: anchor.block_number - 1,
            hash: anchor.parent_hash.clone(),
        },
    ];
    // The miner of the new child was not present in this old template.
    let miner = template.accounts.pop().unwrap();
    assert_eq!(miner.address, env.coinbase);
    execution.coinbase = template.accounts.last().unwrap().address.clone();
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("context.journal");
    let mut server = configured(api, &stale, worker);
    server.receipts = Some(Arc::new(Mutex::new(Journal::open(&journal, 8).unwrap())));
    let chain = chain_options(&server).await;
    let options = &chain["pools"][0]["execution"];
    assert_eq!(options["pancakeBlockContextRefresh"], true);
    assert_eq!(options["evmIndependentLocalSimulation"], false);
    let request = json!({"checkPancakeSourceState":true,"checkPancakeSourceHeader":true,
        "refreshPancakeSourceState":true,"refreshPancakeBlockContext":true});
    let before = server.metrics.simulation_started.load(Ordering::Relaxed);
    for fault in [
        "dependency",
        "missing",
        "parent",
        "hash",
        "replacement",
        "tampered",
        "budget",
    ] {
        let mut body = request.clone();
        let mut first = child.clone();
        let mut second = child.clone();
        let mut target = server.clone();
        let mismatch = "EVM_NODE_RECEIPT_SOURCE_STATE_MISMATCH";
        let error = match fault {
            "dependency" => {
                body.as_object_mut()
                    .unwrap()
                    .remove("refreshPancakeSourceState");
                "INVALID_SIMULATION_REQUEST"
            }
            "missing" => {
                first = Value::Null;
                mismatch
            }
            // Both headers are valid RLP commitments, but the child is orphaned.
            "parent" => {
                first = source["orphan"].clone();
                mismatch
            }
            "hash" => {
                first["hash"] = source["replacement"]["hash"].clone();
                mismatch
            }
            "replacement" => {
                second = source["replacement"].clone();
                "EVM_NODE_RECEIPT_REORGED"
            }
            "tampered" => {
                second["gasLimit"] = json!("0x12345");
                "EVM_NODE_RECEIPT_REORGED"
            }
            "budget" => {
                // 42 configured accounts fit with six header reads. The
                // additional missing miner would exceed this limit by one.
                let mut large = stale.clone();
                while large.fixture.accounts.len() < 42 {
                    let n = large.fixture.accounts.len();
                    large.fixture.accounts.push(FixtureAccount {
                        address: format!("0x{:040x}", 10_000 + n),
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
        rpc.child_headers(&first, &second);
        let (status, response) = post(&target, path, &body, true).await;
        assert!(!status.is_success(), "{fault}");
        assert_eq!(response["error"], error, "{fault}");
        assert_eq!(
            rpc.proof_reads(),
            if error == "EVM_NODE_RECEIPT_REORGED" {
                accounts
            } else {
                0
            },
            "{fault}"
        );
        assert_eq!(
            target.metrics.simulation_started.load(Ordering::Relaxed),
            before
        );
    }
    rpc.child_headers(child, child);
    let (status, evidence) = post(&server, path, &request, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", evidence["error"]);
    assert_eq!(rpc.child_reads(), 2);
    assert_eq!(rpc.proof_reads(), accounts);
    let reference = &refreshed["evidence"];
    let mut proof = reference["sourceAccountProofs"].clone();
    proof["executionContext"] = json!({
        "scope":"H_PLUS_ONE_SHANGHAI_PROJECTION","authority":"HASH_VERIFIED_BSC_HEADER",
        "blockHash":env.block_hash,"parentHash":env.parent_hash,"blockNumber":env.block_number,
        "coinbase":env.coinbase,"baseFee":env.base_fee,"timestamp":env.timestamp,
        "gasLimit":env.gas_limit,"prevrandao":env.prevrandao
    });
    assert_eq!(evidence["sourceAccountProofs"], proof);
    assert_eq!(evidence["bundleHash"], hash(&expected).unwrap());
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
    // The transaction is unchanged. The projected child is part of the
    // fixture digest and hence also changes the receipt and replay commitment.
    let replay = &evidence["preparedExecution"];
    for key in ["preparation_hash", "unsigned_transaction_hash"] {
        assert_eq!(replay[key], reference["preparedExecution"][key], "{key}");
    }
    assert!(replay["simulation"] == evidence["outcome"]);
    assert_eq!(
        evidence["outcome"]["source_fixture_hash"],
        hash(&expected.fixture).unwrap()
    );
    for key in ["source_fixture_hash", "receipt_hash"] {
        assert_ne!(evidence["outcome"][key], reference["outcome"][key], "{key}");
    }
    let mut committed = replay.clone();
    committed.as_object_mut().unwrap().remove("commitment_hash");
    assert_eq!(replay["commitment_hash"], hash(&committed).unwrap());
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
    assert_eq!(
        hash(server.local_simulation.as_ref().unwrap().fixture()).unwrap(),
        hash(&stale.fixture).unwrap()
    );
    let mut old = request;
    old.as_object_mut()
        .unwrap()
        .remove("refreshPancakeBlockContext");
    let (status, response) = post(&server, path, &old, true).await;
    assert!(!status.is_success());
    assert_eq!(response["error"], "SIMULATION_ANCHOR_MISMATCH");
    assert_eq!(
        server.metrics.simulation_started.load(Ordering::Relaxed),
        before + 1
    );
    // Sign this H+1 preparation itself. Discovery and RPC-only replays have
    // their own simulation commitments and cannot authorize this transaction.
    let review_path = path.replace("/simulate-evm", "/review-evm");
    let verify_path = path.replace("/simulate-evm", "/verify-evm");
    let body = json!({"simulationReviewHash":evidence["simulationReviewHash"]});
    let (status, review) = post(&server, &review_path, &body, true).await;
    assert_eq!(status, StatusCode::OK);
    let prepared = &refreshed["prepared"];
    assert_eq!(review["simulationReviewHash"], body["simulationReviewHash"]);
    assert_eq!(review["apiPreparationHash"], prepared["preparationHash"]);
    let mut signed = prepared_signing::signed_request(prepared, key);
    signed["simulationReviewHash"] = body["simulationReviewHash"].clone();
    let initial = journal.metadata().unwrap().len();
    let (status, verified) = post(&server, &verify_path, &signed, true).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(verified["transactionHash"], signed["transactionHash"]);
    assert_eq!(verified["signatureVerified"], true);
    assert_eq!(
        verified["simulationReviewHash"],
        body["simulationReviewHash"]
    );
    assert_eq!(journal.metadata().unwrap().len(), initial);
    signed["persistBinding"] = true.into();
    let (status, registered) = post(&server, &verify_path, &signed, true).await;
    assert_eq!(status, StatusCode::OK);
    let tracking = &registered["tracking"];
    assert_eq!(tracking["transactionHash"], verified["transactionHash"]);
    assert_eq!(
        tracking["registration"]["simulationReviewHash"],
        body["simulationReviewHash"]
    );
    let saved = journal.metadata().unwrap().len();
    assert!(saved > initial);
    let wire = &signed["signedTransaction"].as_str().unwrap()[2..];
    assert!(!verified.to_string().contains(wire));
    assert!(!registered.to_string().contains(wire));
    assert!(!std::fs::read_to_string(&journal).unwrap().contains(wire));
    // A successful replay without a proven child must invalidate the previous
    // review for this same cached preparation, even when the swap is unchanged.
    let matching = configured(api, &expected, worker);
    let (status, local) = post(&matching, path, &json!({}), true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", local["error"]);
    assert!(local.get("simulationReviewHash").is_none());
    let (status, rejected) = post(&server, &review_path, &body, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_REVIEW_MISMATCH");
    let (status, rejected) = post(&server, &verify_path, &signed, true).await;
    assert!(!status.is_success());
    assert_eq!(rejected["error"], "EVM_PREPARATION_REVIEW_MISMATCH");
    assert_eq!(journal.metadata().unwrap().len(), saved);
    let mut output = refreshed.clone();
    output["chain"] = chain;
    output["evidence"] = evidence;
    let discovery =
        pancake_discovery::check(api, rpc, &output, path, source, stale.clone(), worker).await;
    let code = pancake_code::check(api, rpc, &discovery, path, source, stale, worker).await;
    output["review"] = review;
    output["verified"] = verified;
    output["registered"] = registered;
    (output, discovery, code)
}
