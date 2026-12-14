#[path = "transaction_lifecycle/concurrent.rs"]
mod concurrent;
#[path = "support/execution_bank.rs"]
mod execution_bank;
#[path = "support/signed_simulation.rs"]
mod signed_simulation;
#[path = "transaction_lifecycle/tracked.rs"]
mod tracked;
#[path = "transaction_lifecycle/witness.rs"]
mod witness;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use execution_bank::{serve_quote_head, wallet_worker, Bank, AUTH};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use tower::ServiceExt;
async fn call(api: &xone_quote_api::Api, path: &str, value: Value) -> (StatusCode, Value) {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method(if path.starts_with("/v1/transactions/") {
                    "GET"
                } else {
                    "POST"
                })
                .uri(path)
                .header("authorization", format!("Bearer {AUTH}"))
                .header("content-type", "application/json")
                .body(Body::from(value.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        response.status(),
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap(),
    )
}
#[tokio::test]
async fn wallet_submission_requires_signature_evidence_confirmation_and_durable_reconciliation() {
    for mode in [
        "ready",
        "send_uncertain",
        "submit_pending",
        "send_fail",
        "expire_after_send",
        "receipt_mismatch",
        "submit_confirmed",
        "receipt_missing",
    ] {
        let bank = Bank::token2022(1);
        let (url, task) = bank.serve().await;
        let (base, snapshot) = bank.api(&url);
        let mut config = (*base.config).clone();
        drop(base);
        let age = Arc::new(AtomicU64::new(3));
        let mut quote_request = bank.request();
        let owner_task = if mode == "ready" {
            let (owner_url, task) = serve_quote_head(snapshot.reference.clone(), age.clone()).await;
            config.config.journal.source_urls = vec![owner_url];
            quote_request["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":3});
            Some(task)
        } else {
            None
        };
        let directory = tempfile::tempdir().unwrap();
        config.config.api.solana_runtime_manifest = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/token2022.json"
        )
        .into();
        config.config.api.transaction_submission_enabled = true;
        config.config.api.transaction_submission_chains =
            vec![snapshot.reference.block.chain_key.clone()];
        config.config.api.transaction_max_pending = 2;
        config.config.api.transaction_receipt_journal = directory
            .path()
            .join("receipts.ndjson")
            .to_str()
            .unwrap()
            .into();
        let api = xone_quote_api::Api::new(config.clone()).unwrap();
        api.replica.install_baseline(snapshot.clone()).unwrap();
        let (status, q) = call(&api, "/v1/quote-exact-out", quote_request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {q}");
        let id = q["quoteId"].as_str().unwrap();
        if mode == "ready" {
            *bank.mode.lock().unwrap() = "fee_context_ahead".into();
        }
        let(status,p)=call(&api,&format!("/v1/quotes/{id}/prepare"),json!({"sourceTokenAccount":bank.data["sourceTokenAccount"],"createDestinationAta":true})).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {p}");
        *bank.mode.lock().unwrap() = "ready".into();
        let prep = p["preparationHash"].as_str().unwrap();
        let prefix = format!("/v1/quotes/{id}/preparations/{prep}");
        if mode == "ready" {
            assert_eq!(p["statePolicy"], quote_request["statePolicy"]);
            age.store(4, Ordering::Release);
            let (status, error) =
                call(&api, &format!("{prefix}/simulate-independent"), Value::Null).await;
            assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(error["error"], "STATE_TOO_OLD");
            age.store(3, Ordering::Release);
        }
        let mut disabled = config.clone();
        disabled.config.api.transaction_submission_enabled = false;
        disabled.config.api.transaction_receipt_journal.clear();
        disabled.config.api.transaction_max_pending = 0;
        disabled.config.api.transaction_submission_chains.clear();
        let no_send = xone_quote_api::Api::new(disabled).unwrap();
        no_send.replica.install_baseline(snapshot.clone()).unwrap();

        let signed = wallet_worker(
            &bank,
            "sign",
            p["unsignedTransaction"].as_str().unwrap(),
            "ready",
        )
        .await;
        let request = json!({"signedTransaction":signed["signedTransaction"],"evidenceHash":"missing","confirm":true});
        let (status, e) = call(&no_send, &format!("{prefix}/submit"), request.clone()).await;
        assert_ne!(status, StatusCode::OK);
        assert_eq!(e["error"], "TRANSACTION_SUBMISSION_DISABLED");
        drop(no_send);

        let (status, e) = call(&api, &format!("{prefix}/submit"), request.clone()).await;
        assert_ne!(status, StatusCode::OK);
        assert_eq!(e["error"], "INDEPENDENT_SIMULATION_REQUIRED");
        assert!(bank.transactions.lock().unwrap().is_empty());
        let (status, e) = call(&api, &format!("{prefix}/simulate-independent"), Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {e}");
        let mut request = request;
        request["evidenceHash"] = e["evidenceHash"].clone();
        let unsigned_evidence = e;
        let mut tampered = request.clone();
        let mut raw = STANDARD
            .decode(tampered["signedTransaction"].as_str().unwrap())
            .unwrap();
        raw[1] ^= 1;
        tampered["signedTransaction"] = STANDARD.encode(raw).into();
        let calls_before = bank.calls.lock().unwrap().len();
        for action in ["verify-signature", "submit"] {
            let (status, e) = call(&api, &format!("{prefix}/{action}"), tampered.clone()).await;
            assert_ne!(status, StatusCode::OK);
            assert_eq!(e["error"], "WALLET_SIGNATURE_INVALID");
        }
        assert_eq!(bank.calls.lock().unwrap().len(), calls_before);
        let mut no_confirm = request.clone();
        no_confirm["confirm"] = false.into();
        let (status, e) = call(&api, &format!("{prefix}/submit"), no_confirm).await;
        assert_ne!(status, StatusCode::OK);
        assert_eq!(e["error"], "TRANSACTION_CONFIRMATION_REQUIRED");
        let (status, e) = call(&api, &format!("{prefix}/verify-signature"), request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{e}");
        assert!(e["signature"] == signed["signature"]);
        assert_eq!(e["submitted"], false);
        if mode == "ready" {
            age.store(4, Ordering::Release);
            let calls_before = bank.calls.lock().unwrap().len();
            for action in ["verify-signature", "submit"] {
                let (status, error) =
                    call(&api, &format!("{prefix}/{action}"), request.clone()).await;
                assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                assert_eq!(error["error"], "STATE_TOO_OLD");
            }
            assert_eq!(bank.calls.lock().unwrap().len(), calls_before);
            assert!(bank.transactions.lock().unwrap().is_empty());
            age.store(3, Ordering::Release);
            let original_slot = p["observedSlot"].as_u64().unwrap();
            assert_eq!(p["costs"]["feeObservedSlot"], original_slot + 1);
            for (fault, expected) in [
                ("preflight_fee_stale", "PREPARATION_STALE_RPC"),
                ("preflight_fee_missing", "PREPARATION_STALE_RPC"),
                ("preflight_fee_string", "PREPARATION_STALE_RPC"),
                ("preflight_fee_changed", "PREPARATION_FEE_CHANGED"),
                ("preflight_account_stale", "PREPARATION_STALE_RPC"),
                ("preflight_simulation_stale", "PREPARATION_STALE_RPC"),
            ] {
                // Allow the newer preparation fee floor through the blockhash check.
                *bank.mode.lock().unwrap() = fault.into();
                let (status, e) = call(&api, &format!("{prefix}/submit"), request.clone()).await;
                assert_ne!(status, StatusCode::OK, "{fault}: {e}");
                assert_eq!(e["error"], expected, "{fault}: {e}");
                assert!(bank.transactions.lock().unwrap().is_empty());
                let journal_path = directory.path().join("receipts.ndjson");
                assert_eq!(std::fs::metadata(journal_path).unwrap().len(), 0, "{fault}");
            }
            *bank.mode.lock().unwrap() = "preflight_simulation_mismatch".into();
            let (status, e) = call(&api, &format!("{prefix}/submit"), request.clone()).await;
            assert_ne!(status, StatusCode::OK);
            assert_eq!(e["error"], "PREPARATION_SIMULATION_AMOUNT_MISMATCH");
            assert_eq!(
                bank.calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|v| v.as_str() == "sendTransaction")
                    .count(),
                0
            );
            *bank.mode.lock().unwrap() = "wrong_chain".into();
            let (status, e) = call(&api, &format!("{prefix}/submit"), request.clone()).await;
            assert_ne!(status, StatusCode::OK);
            assert_eq!(e["error"], "PREPARATION_WRONG_CHAIN");
            *bank.mode.lock().unwrap() = "ready".into();
            let mut wrong = request.clone();
            wrong["evidenceHash"] = "other".into();
            let calls_before = bank.calls.lock().unwrap().len();
            let (status, e) = call(&api, &format!("{prefix}/submit"), wrong).await;
            assert_ne!(status, StatusCode::OK);
            assert_eq!(e["error"], "INDEPENDENT_SIMULATION_REQUIRED");
            assert_eq!(bank.calls.lock().unwrap().len(), calls_before);
            assert!(bank.transactions.lock().unwrap().is_empty());
        }
        *bank.mode.lock().unwrap() = if mode == "ready" {
            "preflight_advancing"
        } else {
            mode
        }
        .into();
        let (status, receipt) = if mode == "ready" {
            let path = format!("{prefix}/submit");
            let (first, second) = tokio::join!(
                call(&api, &path, request.clone()),
                call(&api, &path, request.clone())
            );
            assert_eq!(first.0, StatusCode::OK, "{}", first.1["error"]);
            assert_eq!(second.0, StatusCode::OK, "{}", second.1["error"]);
            assert!(first.1 == second.1);
            first
        } else {
            call(&api, &format!("{prefix}/submit"), request.clone()).await
        };
        assert_eq!(status, StatusCode::OK, "{mode}: {}", receipt["error"]);
        assert!(receipt["signature"] == signed["signature"]);
        signed_simulation::check(&receipt, &unsigned_evidence);
        let fee_witness = receipt["feePreflight"].clone();
        let last = &fee_witness["finalBlockhashValidity"];
        assert_eq!(last["lastValidBlockHeight"], p["lastValidBlockHeight"]);
        assert_eq!(last["recentBlockhash"], p["recentBlockhash"]);
        assert_eq!(
            fee_witness["finalizedBlockReview"],
            json!({
                "primaryFingerprint":xone_execution_preparation::solana_rpc_fingerprint(&url),
                "witnessFingerprint":null,
                "accountBlock":{"slot":p["observedSlot"],"blockhash":p["finalizedBlocks"]["accounts"]["blockhash"]},
                "blocksHash":xone_domain::hash(&p["finalizedBlocks"]).unwrap()
            })
        );
        assert_eq!(fee_witness["sourceAuthority"], "SUBMISSION_RPC_OBSERVATION");
        assert_eq!(fee_witness["sameBankClaimed"], false);
        assert_eq!(fee_witness["networkFeeNative"], "5000");
        assert_eq!(
            fee_witness["feeMessageSha256"],
            json!(format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(
                    &STANDARD
                        .decode(request["signedTransaction"].as_str().unwrap())
                        .unwrap()[65..]
                )
            ))
        );
        assert_eq!(
            fee_witness["transactionSha256"],
            json!(format!(
                "{:x}",
                <sha2::Sha256 as sha2::Digest>::digest(
                    STANDARD
                        .decode(request["signedTransaction"].as_str().unwrap())
                        .unwrap()
                )
            ))
        );
        assert_eq!(fee_witness["preparationHash"], prep);
        if mode == "ready" {
            let slot = p["observedSlot"].as_u64().unwrap();
            assert_eq!(fee_witness["preparationMinimumContextSlot"], slot + 1);
            assert_eq!(fee_witness["blockhashValidity"]["observedSlot"], slot + 2);
            assert_eq!(fee_witness["feeObservedSlot"], slot + 3);
            assert_eq!(fee_witness["accountObservedSlot"], slot + 4);
            assert_eq!(fee_witness["simulationObservedSlot"], slot + 5);
            assert_eq!(last["blockHeight"], p["lastValidBlockHeight"]);
            assert_eq!(fee_witness["minimumSendContextSlot"], slot + 6);
            let trace = bank.requests.lock().unwrap().clone();
            let checks: Vec<_> = trace
                .iter()
                .rev()
                .take_while(|q| q["method"] != "simulateTransaction")
                .collect();
            assert_eq!(checks.len(), 3);
            assert_eq!(checks[2]["method"], "getBlockHeight");
            assert_eq!(checks[2]["params"][0]["minContextSlot"], slot + 5);
            assert_eq!(checks[1]["method"], "isBlockhashValid");
            assert_eq!(checks[1]["params"][0], p["recentBlockhash"]);
            assert_eq!(checks[1]["params"][1]["minContextSlot"], slot + 5);
            assert_eq!(checks[0]["method"], "sendTransaction");
            assert_eq!(checks[0]["params"][1]["minContextSlot"], slot + 6);
        }
        assert_eq!(
            receipt["state"],
            if mode == "send_uncertain" {
                "UNKNOWN"
            } else {
                "SUBMITTED"
            }
        );
        let calls_before = bank.calls.lock().unwrap().len();
        let mut wrong = request.clone();
        wrong["evidenceHash"] = fee_witness["signedSimulation"]["signedEvidenceHash"].clone();
        let (status, error) = call(&api, &format!("{prefix}/submit"), wrong).await;
        assert_ne!(status, StatusCode::OK);
        assert_eq!(error["error"], "INDEPENDENT_SIMULATION_REQUIRED");
        let (status, duplicate) = call(&api, &format!("{prefix}/submit"), request).await;
        assert_eq!(status, StatusCode::OK, "{}", duplicate["error"]);
        assert!(duplicate["feePreflight"] == fee_witness);
        assert_eq!(bank.calls.lock().unwrap().len(), calls_before);
        assert_eq!(
            bank.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.as_str() == "sendTransaction")
                .count(),
            1,
            "{mode}"
        );
        // Simulate server restart: only the fsynced journal survives, no quote/prep cache.
        drop(api);
        let api = xone_quote_api::Api::new(config.clone()).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let path = format!("/v1/transactions/{}", signed["signature"].as_str().unwrap());
        let (status, receipt) = call(&api, &path, Value::Null).await;
        assert_eq!(status, StatusCode::OK, "{mode}: {}", receipt["error"]);
        assert!(receipt["feePreflight"] == fee_witness);
        let expected = match mode {
            "submit_pending" => "PROCESSED",
            "send_fail" => "FAILED",
            "expire_after_send" => "EXPIRED",
            "receipt_mismatch" => "SETTLEMENT_MISMATCH",
            "submit_confirmed" => "CONFIRMED",
            "receipt_missing" => "RECEIPT_PENDING",
            _ => "FINALIZED",
        };
        assert_eq!(receipt["state"], expected, "{mode}: {receipt}");
        if matches!(
            mode,
            "ready" | "send_fail" | "submit_pending" | "submit_confirmed"
        ) {
            let minimum = fee_witness["minimumSendContextSlot"].as_u64().unwrap();
            check_recovery(config, expected, minimum);
        }
        if mode == "expire_after_send" {
            let page = tracked::page(&api, json!({})).await;
            assert_eq!(page["items"][0]["receipt"], receipt);
        }
        if matches!(mode, "ready" | "send_uncertain") {
            assert_eq!(receipt["settlement"]["verified"], true);
            assert_eq!(receipt["settlement"]["actualInput"], "1502");
            assert_eq!(receipt["settlement"]["actualOutput"], "1000");
        }
        if matches!(
            mode,
            "submit_pending" | "submit_confirmed" | "receipt_missing"
        ) {
            *bank.mode.lock().unwrap() = "ready".into();
            let (status, receipt) = call(&api, &path, Value::Null).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(receipt["state"], "FINALIZED");
        }
        assert_eq!(
            bank.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.as_str() == "sendTransaction")
                .count(),
            1
        );
        drop(api);
        task.abort();
        if let Some(task) = owner_task {
            task.abort();
        }
    }
}

// Single-source observations have no witness digest. Rewrite the hash chain
// too, so recovery must check the contents of the first observation itself.
fn check_recovery(mut config: xone_config::ConfigSnapshot, state: &str, minimum: u64) {
    let original = std::path::PathBuf::from(&config.config.api.transaction_receipt_journal);
    let copy = original.with_file_name("rehash.ndjson");
    config.config.api.transaction_receipt_journal = copy.to_str().unwrap().into();
    witness::copy_journal(&original, &copy, |_| {});
    drop(xone_quote_api::Api::new(config.clone()).unwrap());

    let reject = |field: &str, replacement: Value| {
        let mut changed = false;
        witness::copy_journal(&original, &copy, |r| {
            if r["state"] != state {
                return;
            }
            assert_eq!(r["schemaVersion"], 5);
            assert!(r["witness"].is_null());
            if field == "/failureFee" {
                // Omitted optional fields must stay omitted after deserialization.
                assert!(r.as_object_mut().unwrap().remove("failureFee").is_some());
            } else {
                let value = r.pointer_mut(field).unwrap();
                assert_ne!(value, &replacement);
                *value = replacement.clone();
            }
            changed = true;
        });
        assert!(changed);
        let error = xone_quote_api::Api::new(config.clone())
            .err()
            .unwrap_or_else(|| panic!("accepted {state} with inconsistent {field}"));
        assert_eq!(error.0, "RECEIPT_JOURNAL_CORRUPT", "{state} {field}");
    };
    reject("/slot", json!(minimum - 1));
    reject("/confirmationStatus", Value::Null);
    match state {
        "FINALIZED" | "CONFIRMED" => {
            reject("/settlement/verified", json!(false));
            reject("/settlement/actualInput", json!("0"));
            reject("/settlement/actualOutput", json!("999"));
            reject("/settlement/minBuyAmount", json!("999"));
            reject("/settlement/payerLamportDelta", json!("0"));
            reject("/settlement/costs/networkFeeNative", json!("5001"));
            reject("/settlement/transactionSha256", json!("0".repeat(64)));
            reject("/settlement", Value::Null);
        }
        "FAILED" => {
            reject("/failureFee/payerLamportDelta", json!("-5001"));
            reject("/failureFee/networkFeeNative", json!("5001"));
            reject("/failureFee/observedTokenRollbackMatched", json!(false));
            reject("/failureFee/transactionSha256", json!("0".repeat(64)));
            reject("/failureFee", Value::Null);
            reject("/error", Value::Null);
        }
        "PROCESSED" => reject("/settlement", json!({"verified":true})),
        _ => unreachable!(),
    }
}
