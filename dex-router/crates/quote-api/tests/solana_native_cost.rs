//! Actual quote/preparation HTTP and original SBF execution across Solana families.
#[path = "support/execution_bank.rs"]
mod execution_bank;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use execution_bank::{Bank, AUTH};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;
async fn request(api: &xone_quote_api::Api, path: &str, input: Value) -> (StatusCode, Value) {
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {AUTH}"))
                .header("content-type", "application/json")
                .body(Body::from(input.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 8 << 20).await.unwrap()).unwrap();
    (status, value)
}
async fn call(api: &xone_quote_api::Api, path: &str, input: Value) -> Value {
    let (status, value) = request(api, path, input).await;
    assert_eq!(status, StatusCode::OK, "{path}: {value}");
    value
}
fn number(value: &Value, key: &str) -> u64 {
    value[key].as_str().unwrap().parse().unwrap()
}

#[tokio::test]
async fn solana_preparation_restarts_account_and_fee_reads_on_one_backup_source() {
    let primary = Bank::new();
    let backup = Bank::new();
    *primary.mode.lock().unwrap() = "expired_blockhash".into();
    *backup.mode.lock().unwrap() = "fee_context_ahead".into();
    let (left, primary_task) = primary.serve().await;
    let (right, backup_task) = backup.serve().await;
    let (api, _) = primary.api_with_rpc_sources(&[left, right.clone()], None, None);
    let quote = call(&api, "/v1/quote-exact-out", primary.request()).await;
    let path = format!("/v1/quotes/{}/prepare", quote["quoteId"].as_str().unwrap());
    let mut options = primary.preparation();
    options["simulate"] = false.into();
    let prepared = call(&api, &path, options.clone()).await;
    assert_eq!(prepared["ready"], true);
    assert_eq!(prepared["rpcSourceSelection"]["selectedSourceIndex"], 1);
    assert_eq!(prepared["rpcSourceSelection"]["attemptedSources"], 2);
    assert_eq!(
        prepared["rpcSourceSelection"]["selectedSourceFingerprint"],
        xone_execution_preparation::solana_rpc_fingerprint(&right)
    );
    assert_eq!(
        prepared["costs"]["feeObservedSlot"].as_u64().unwrap(),
        prepared["observedSlot"].as_u64().unwrap() + 1
    );
    for bank in [&primary, &backup] {
        let methods = bank.calls.lock().unwrap();
        assert!(methods.iter().any(|method| method == "getMultipleAccounts"));
        assert!(methods.iter().any(|method| method == "getFeeForMessage"));
    }
    *primary.mode.lock().unwrap() = "minimum_context_not_reached".into();
    let after_stale = call(&api, &path, options.clone()).await;
    assert_eq!(after_stale["rpcSourceSelection"]["selectedSourceIndex"], 1);
    assert_eq!(
        after_stale["costs"]["accountSnapshotHash"],
        prepared["costs"]["accountSnapshotHash"]
    );
    let backup_before = backup.calls.lock().unwrap().len();
    *primary.mode.lock().unwrap() = "preflight_fee_missing".into();
    let (status, body) = request(&api, &path, options).await;
    assert!(!status.is_success(), "{body}");
    assert_eq!(backup.calls.lock().unwrap().len(), backup_before);
    primary_task.abort();
    backup_task.abort();
}

fn export_lineage(name: &str, quote: &Value, prepared: &Value, bank: &Bank) {
    if let Some(dir) = std::env::var_os("XONE_LINEAGE_FIXTURE_DIR").filter(|d| !d.is_empty()) {
        std::fs::create_dir_all(&dir).unwrap();
        let file = std::fs::File::create_new(std::path::Path::new(&dir).join(name)).unwrap();
        serde_json::to_writer(
            file,
            &json!({"quote":quote,"prepared":prepared,"caller":bank.data["caller"]}),
        )
        .unwrap();
    }
}

#[tokio::test]
async fn solana_preparation_binds_finalized_blocks_and_fails_closed_on_conflicts() {
    let primary = Bank::new();
    let backup = Bank::new();
    let (left, primary_task) = primary.serve().await;
    let (right, backup_task) = backup.serve().await;
    let (api, snapshot) = primary.api_with_rpc_sources(&[left, right], None, None);
    let quote = call(&api, "/v1/quote-exact-out", primary.request()).await;
    let path = format!("/v1/quotes/{}/prepare", quote["quoteId"].as_str().unwrap());
    let mut options = primary.preparation();
    options["simulate"] = false.into();

    let block = &snapshot.reference.block;
    let same_slot = call(&api, &path, options.clone()).await;
    let blocks = &same_slot["finalizedBlocks"];
    assert_eq!(blocks["relationship"], "SAME_SLOT");
    assert_eq!(blocks["quote"], blocks["accounts"]);
    assert_eq!(blocks["quote"]["slot"], block.number_or_slot);
    assert_eq!(blocks["quote"]["blockhash"], block.hash);
    assert_eq!(blocks["quote"]["timestampMs"], block.timestamp_ms);
    assert!(blocks.get("intermediates").is_none());
    export_lineage("same.json", &quote, &same_slot, &primary);

    *primary.mode.lock().unwrap() = "next_finalized_account_block".into();
    let next_slot = call(&api, &path, options.clone()).await;
    let blocks = &next_slot["finalizedBlocks"];
    assert_eq!(blocks["relationship"], "DIRECT_PARENT");
    assert_eq!(blocks["accounts"]["slot"], block.number_or_slot + 1);
    assert_eq!(blocks["accounts"]["previousBlockhash"], block.hash);
    assert!(blocks.get("intermediates").is_none());
    export_lineage("direct.json", &quote, &next_slot, &primary);

    for (mode, depth) in [("lineage_ok", 3_u64), ("lineage_limit", 32)] {
        *primary.mode.lock().unwrap() = mode.into();
        primary.requests.lock().unwrap().clear();
        let prepared = call(&api, &path, options.clone()).await;
        let blocks = &prepared["finalizedBlocks"];
        assert_eq!(blocks["relationship"], "VERIFIED_ANCESTRY");
        assert_eq!(blocks["quote"], same_slot["finalizedBlocks"]["quote"]);
        let middle = blocks["intermediates"].as_array().unwrap();
        assert_eq!(middle.len() as u64, depth - 1);
        let mut parent = &blocks["quote"];
        for child in middle.iter().chain([&blocks["accounts"]]) {
            assert_eq!(child["parentSlot"], parent["slot"]);
            assert_eq!(child["previousBlockhash"], parent["blockhash"]);
            assert_eq!(child["slot"], parent["slot"].as_u64().unwrap() + 2);
            parent = child;
        }
        assert_eq!(parent["slot"], prepared["observedSlot"]);
        let reads: Vec<_> = primary
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "getBlock")
            .map(|r| r["params"][0].as_u64().unwrap())
            .collect();
        let anchor = block.number_or_slot;
        let expected: Vec<_> = std::iter::once(anchor)
            .chain((1..=depth).rev().map(|n| anchor + 2 * n))
            .collect();
        assert_eq!(reads, expected);
        if mode == "lineage_ok" {
            export_lineage("multi.json", &quote, &prepared, &primary);
        }
    }

    for mode in [
        "conflicting_quote_block",
        "conflicting_account_block",
        "lineage_fork",
        "lineage_cross",
        "lineage_repeat",
        "lineage_over",
    ] {
        *primary.mode.lock().unwrap() = mode.into();
        primary.calls.lock().unwrap().clear();
        let (status, body) = request(&api, &path, options.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT, "{mode}");
        let expected = if mode == "lineage_over" {
            "PREPARATION_ANCESTRY_LIMIT"
        } else {
            "PREPARATION_BLOCK_CONFLICT"
        };
        assert_eq!(body["error"], expected, "{mode}");
        let calls = primary.calls.lock().unwrap();
        assert!(calls.iter().filter(|m| *m == "getBlock").count() <= 33);
        assert!(backup.calls.lock().unwrap().is_empty());
    }

    *primary.mode.lock().unwrap() = "lineage_missing".into();
    let restarted = call(&api, &path, options.clone()).await;
    assert_eq!(restarted["rpcSourceSelection"]["selectedSourceIndex"], 1);
    assert_eq!(restarted["finalizedBlocks"], same_slot["finalizedBlocks"]);
    assert_eq!(restarted["observedSlot"], same_slot["observedSlot"]);
    for method in ["getMultipleAccounts", "getFeeForMessage", "getBlock"] {
        assert!(backup.calls.lock().unwrap().iter().any(|m| m == method));
    }

    *primary.mode.lock().unwrap() = "missing_finalized_block".into();
    let restarted = call(&api, &path, options).await;
    assert_eq!(restarted["rpcSourceSelection"]["selectedSourceIndex"], 1);
    assert_eq!(restarted["finalizedBlocks"], same_slot["finalizedBlocks"]);
    assert_eq!(
        restarted["costs"]["accountSnapshotHash"],
        same_slot["costs"]["accountSnapshotHash"]
    );
    primary_task.abort();
    backup_task.abort();
}

#[tokio::test]
async fn solana_native_cost_actual_http_binds_message_fee_funding_and_original_sbf() {
    let mut banks = vec![
        Bank::new(),
        Bank::token2022(0),
        Bank::raydium(0),
        Bank::raydium_funding(0),
        Bank::pump_amm(0),
        Bank::pump_curve(0),
        Bank::orca(0),
        Bank::orca_adaptive(0),
        Bank::rayclmm(0),
        Bank::rayclmm_advanced(0),
    ];
    banks.extend((1..10).map(Bank::raydium_funding));
    let ahead = Bank::new();
    *ahead.mode.lock().unwrap() = "fee_context_ahead".into();
    banks.push(ahead);
    assert_eq!(banks.len(), 20);
    for (i, bank) in banks.into_iter().enumerate() {
        let (url, task) = bank.serve().await;
        let (api, _) = bank.api_with_manifest(
            &url,
            Some(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/sbf-runtime/rpc-capture.json"
            )),
        );
        let mut request = bank.request();
        let exact = bank.data.get("exactOut").is_none_or(|v| v == true);
        if !exact {
            request["kind"] = "EXACT_IN".into();
            request.as_object_mut().unwrap().remove("buyAmount");
            request.as_object_mut().unwrap().remove("maxSellAmount");
            request["sellAmount"] = bank.data["sellAmount"].clone();
        }
        let quote = call(
            &api,
            if exact {
                "/v1/quote-exact-out"
            } else {
                "/v1/quote"
            },
            request,
        )
        .await;
        let mut input = if bank.data["preparationOptions"].is_object() {
            bank.data["preparationOptions"].clone()
        } else {
            bank.preparation()
        };
        input["simulate"] = false.into();
        let p = call(
            &api,
            &format!("/v1/quotes/{}/prepare", quote["quoteId"].as_str().unwrap()),
            input,
        )
        .await;
        assert_eq!(p["ready"], true, "{i}: {p}");
        let c = &p["costs"];
        assert_eq!(c["status"], "MESSAGE_BOUND_RPC_ESTIMATE");
        assert_eq!(c["sourceAuthority"], "PREPARATION_RPC_OBSERVATION");
        assert_eq!(c["nativeUnit"], "LAMPORTS");
        assert_eq!(c["networkFeeNative"], p["feeLamports"]);
        assert_eq!(c["nativeKnownSubtotal"], p["feeLamports"]);
        assert_eq!(c["nativeFundingRequired"], p["totalFundingLamports"]);
        let principal = if p["sourceNativeSol"] == true {
            number(&p, "requiredInput")
        } else {
            number(&p, "wrapLamports")
        };
        assert_eq!(
            number(&p, "totalFundingLamports"),
            number(&p, "feeLamports") + number(&p, "rentLamports") + principal
        );
        assert_eq!(
            c["expectedRetainedRentDepositNative"],
            (number(&p, "rentLamports") - number(&p, "rentRefundLamports")).to_string()
        );
        let message = STANDARD
            .decode(p["messageBase64"].as_str().unwrap())
            .unwrap();
        assert_eq!(c["messageSha256"], format!("{:x}", Sha256::digest(message)));
        assert_eq!(
            c["accountSnapshotHash"],
            p["accountSnapshot"]["snapshotHash"]
        );
        assert!(c["feeObservedSlot"].as_u64().unwrap() >= p["observedSlot"].as_u64().unwrap());
        if i == 19 {
            assert_eq!(
                c["feeObservedSlot"].as_u64().unwrap(),
                p["observedSlot"].as_u64().unwrap() + 1
            );
        }
        assert_eq!(c["feeContextPolicy"], "MIN_CONTEXT_SLOT_NOT_SAME_BANK");
        assert_eq!(c["historicalBankVerified"], false);
        assert!(c["totalNativeEstimate"].is_null());
        assert!(c["netBuyAmountEstimate"].is_null());
        assert_eq!(p["submitted"], false);
        let evidence = call(
            &api,
            &format!(
                "/v1/quotes/{}/preparations/{}/simulate-independent",
                quote["quoteId"].as_str().unwrap(),
                p["preparationHash"].as_str().unwrap()
            ),
            Value::Null,
        )
        .await;
        assert_eq!(evidence["actualInput"], p["quotedInput"], "{i}: {evidence}");
        assert_eq!(
            evidence["actualOutput"], p["quotedOutput"],
            "{i}: {evidence}"
        );
        assert_eq!(evidence["sourceBankUnchanged"], true);
        assert_eq!(evidence["feeLamports"], c["networkFeeNative"]);
        if let Ok(folder) = std::env::var("XONE_SOLANA_NATIVE_COST_DIR") {
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                std::path::Path::new(&folder).join(format!("case-{i}.json")),
                serde_json::to_vec_pretty(
                    &json!({"quote":quote,"preparation":p,"evidence":evidence}),
                )
                .unwrap(),
            )
            .unwrap();
        }
        task.abort();
    }
}
