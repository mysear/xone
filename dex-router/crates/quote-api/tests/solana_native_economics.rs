//! Real HTTP handlers, original SBF and signed receipts for native-unit economics.
#[path = "support/execution_bank.rs"]
mod execution_bank;
#[path = "support/signed_simulation.rs"]
mod signed_simulation;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use execution_bank::{wallet_worker, Bank, AUTH};
use serde_json::{json, Value};
use tower::ServiceExt;
async fn call(api: &xone_quote_api::Api, path: &str, value: Value) -> Value {
    let r = api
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
    let status = r.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(r.into_body(), 8 << 20).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{}", value["error"]);
    value
}
fn number(v: &Value, key: &str) -> u64 {
    v[key].as_str().unwrap().parse().unwrap()
}

#[path = "support/solana_route_economics.rs"]
mod solana_route_economics;

type RunningBank = (
    xone_quote_api::Api,
    xone_domain::Snapshot,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
);

async fn same_bank(bank: &mut Bank, extra: Option<xone_domain::Pool>, price: u64) -> RunningBank {
    same_bank_with_gate(bank, extra, price, None).await
}

async fn same_bank_with_gate(
    bank: &mut Bank,
    extra: Option<xone_domain::Pool>,
    price: u64,
    gate: Option<std::sync::Arc<solana_route_economics::busy::Gate>>,
) -> RunningBank {
    use axum::extract::Query;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    if price > 0 {
        let data = Arc::make_mut(&mut bank.data);
        data["priorityMessageFees"] = true.into();
        data["accounts"][execution_bank::COMPUTE_BUDGET] = json!({
            "owner":"NativeLoader1111111111111111111111111111111",
            "executable":true,"lamports":1,"data":["Y29tcHV0ZV9idWRnZXRfcHJvZ3JhbQ==","base64"]
        });
    }
    let inputs = Arc::make_mut(&mut bank.data)["accounts"]
        .as_object_mut()
        .unwrap();
    for account in inputs.values_mut().filter_map(Value::as_object_mut) {
        account.entry("rentEpoch").or_insert(json!(u64::MAX));
    }
    *bank.mode.lock().unwrap() = "candidate_fee_same_bank".into();
    let (url, rpc_task) = bank.serve().await;
    let (initial, mut snapshot) = bank.api_with_manifest(
        &url,
        Some(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/rpc-capture.json"
        )),
    );
    let mut config = initial.config.as_ref().clone();
    drop(initial);
    snapshot.reference.block.hash = bank.data["blockhash"].as_str().unwrap().into();
    snapshot.reference.block.parent_hash = bank.data["genesis"].as_str().unwrap().into();
    if let Some(pool) = extra {
        snapshot.pools.push(pool);
        snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
        config.config.routing.max_splits = 2;
        config.config.routing.split_parts = 2;
    }
    let source = json!({"version":1,"kind":"YELLOWSTONE_INDEPENDENT_VERSIONED_BANK","bank_id":51});
    snapshot.source = source.to_string();
    let reference = snapshot.reference.clone();
    let accounts = bank.data["accounts"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, account)| account.is_object())
        .map(|(key, account)| {
            let digest = xone_domain::hash(&(
                &account["owner"],
                &account["lamports"],
                &account["executable"],
                &account["rentEpoch"],
                &account["data"][0],
            ))
            .unwrap();
            (
                key.clone(),
                json!({"writeSlot":reference.block.number_or_slot,"writeBankId":51,
                "writeVersion":9,"accountSha256":digest}),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let owner_url = format!("http://{}", owner.local_addr().unwrap());
    if let Some(gate) = &gate {
        gate.configure(&mut config);
    }
    let app = axum::Router::new().route("/internal/chains/{chain}/execution-bank", axum::routing::get(
        move |Query(query): Query<BTreeMap<String, String>>| {
            let gate = gate.clone();
            let reference = reference.clone();
            let source = source.clone();
            let versions = query["keys"].split(',').filter_map(|key|
                accounts.get(key).map(|version| (key.to_owned(), version.clone())))
                .collect::<BTreeMap<_, _>>();
            async move {
                if let Some(gate) = gate {
                    gate.before_witness().await;
                }
                axum::Json(json!({"version":1,"snapshotRef":reference,"source":source,"accounts":versions}))
            }
        },
    ));
    let owner_task = tokio::spawn(async move { axum::serve(owner, app).await.unwrap() });
    config.config.journal.source_urls = vec![owner_url];
    config.config.simulation.solana_candidate_cost_max_plans = 4;
    config
        .config
        .simulation
        .solana_compute_unit_price_micro_lamports = price;
    config.config.simulation.timeout_ms = 20_000;
    let api = xone_quote_api::Api::new(config).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    (api, snapshot, rpc_task, owner_task)
}

#[tokio::test]
async fn solana_quote_ranks_same_bank_network_fee_and_falls_back_on_an_ahead_fee_slot() {
    for (index, exact, path) in [(0, false, "/v1/quote"), (3, true, "/v1/quote-exact-out")] {
        let mut bank = Bank::pump_curve(index);
        let (api, snapshot, rpc_task, owner_task) = same_bank(&mut bank, None, 0).await;
        let mut request = bank.request();
        if !exact {
            request["kind"] = "EXACT_IN".into();
            request.as_object_mut().unwrap().remove("buyAmount");
            request.as_object_mut().unwrap().remove("maxSellAmount");
            request["sellAmount"] = bank.data["sellAmount"].clone();
        }
        let priced = call(&api, path, request.clone()).await;
        let ranking = &priced["quality"]["costRanking"];
        assert_eq!(ranking["costAdjustmentApplied"], true, "{ranking}");
        assert_eq!(priced["costs"]["networkFeeNative"], "5000");
        assert_eq!(
            priced["costs"]["sourceEvidence"]["feeBank"]["blockhash"],
            snapshot.reference.block.hash
        );
        let amount = i128::from(number(
            &priced,
            if exact {
                "requiredSellAmount"
            } else {
                "grossBuyAmount"
            },
        ));
        assert_eq!(
            priced["costs"]["rankingObjective"]["signedAmountAtoms"],
            (amount + if exact { 5000 } else { -5000 }).to_string()
        );
        let net = if exact {
            "netSellAmountEstimate"
        } else {
            "netBuyAmountEstimate"
        };
        assert_eq!(priced.get(net), Some(&Value::Null));
        assert_eq!(
            priced["unavailableReason"],
            "COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE"
        );
        assert_eq!(
            priced["feeAdjustedAmount"],
            json!({
                "token": request[if exact { "sellToken" } else { "buyToken" }],
                "baseAtoms": amount.to_string(),
                "feeAtoms": "5000",
                "signedAmountAtoms": (amount + if exact { 5000 } else { -5000 }).to_string(),
                "chainFeeCompleteness": "PREPARED_MESSAGE_SBF_NETWORK_FEE",
                "rankingApplied": true,
                "valuationTimestampMs": null,
            })
        );
        assert_eq!(priced["verification"]["level"], "INDICATIVE");
        *bank.mode.lock().unwrap() = "candidate_fee_ahead".into();
        let fallback = call(&api, path, request).await;
        assert_eq!(fallback.get(net), Some(&Value::Null));
        assert_eq!(fallback.get("feeAdjustedAmount"), Some(&Value::Null));
        assert_eq!(
            fallback["unavailableReason"],
            "SOLANA_CANDIDATE_FEE_BANK_MOVED"
        );
        assert_eq!(fallback["requiredSellAmount"], priced["requiredSellAmount"]);
        assert_eq!(fallback["grossBuyAmount"], priced["grossBuyAmount"]);
        assert_eq!(
            fallback["quality"]["costRanking"]["costAdjustmentApplied"],
            false
        );
        assert!(fallback["quality"]["costRanking"]["unavailableReasons"]
            ["SOLANA_CANDIDATE_FEE_BANK_MOVED"]
            .as_u64()
            .is_some_and(|count| count > 0));
        for task in [rpc_task, owner_task] {
            task.abort();
            let _ = task.await;
        }
    }
}

#[tokio::test]
async fn native_economics_original_sbf_and_signed_receipts_use_actual_amounts_and_separate_deposits(
) {
    let mut banks: Vec<(Bank, bool)> = (0..6).map(|i| (Bank::pump_curve(i), i == 5)).collect();
    banks.extend([1usize, 2, 4, 5].map(|i| (Bank::raydium_funding(i), false)));
    banks.push((Bank::new(), false));
    for (index, (bank, create)) in banks.into_iter().enumerate() {
        let (url, task) = bank.serve().await;
        let (initial, snapshot) = bank.api_with_manifest(
            &url,
            Some(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/sbf-runtime/rpc-capture.json"
            )),
        );
        let directory = tempfile::tempdir().unwrap();
        let mut config = initial.config.as_ref().clone();
        drop(initial);
        config.config.api.transaction_submission_enabled = true;
        config.config.api.transaction_submission_chains =
            vec![snapshot.reference.block.chain_key.clone()];
        config.config.api.transaction_max_pending = 2;
        config.config.api.transaction_receipt_journal =
            directory.path().join("receipts").to_str().unwrap().into();
        let api = xone_quote_api::Api::new(config.clone()).unwrap();
        api.replica.install_baseline(snapshot.clone()).unwrap();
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
            request.clone(),
        )
        .await;
        let id = quote["quoteId"].as_str().unwrap();
        let mut options = if bank.data["preparationOptions"].is_object() {
            bank.data["preparationOptions"].clone()
        } else {
            bank.preparation()
        };
        options["simulate"] = false.into();
        if create {
            options["createDestinationAta"] = true.into();
        }
        let p = call(&api, &format!("/v1/quotes/{id}/prepare"), options).await;
        assert_eq!(p["ready"], true);
        let prefix = format!(
            "/v1/quotes/{id}/preparations/{}",
            p["preparationHash"].as_str().unwrap()
        );
        let evidence = call(&api, &format!("{prefix}/simulate-independent"), Value::Null).await;
        let cost = &evidence["costs"];
        assert_eq!(cost["sourceAuthority"], "RPC_CAPTURE_SBF_EXECUTION");
        assert_eq!(cost["quoteRankingApplied"], false);
        assert_eq!(cost["independentProductionVerification"], false);
        let input = number(&evidence, "actualInput");
        let output = number(&evidence, "actualOutput");
        let fee = number(&evidence, "feeLamports");
        let rent = number(&p, "rentLamports") - number(&p, "rentRefundLamports");
        let native_input = p["sourceNativeSol"] == true || p["refundWrappedSource"] == true;
        let native_output = p["destinationNativeSol"] == true || p["unwrapDestinationSol"] == true;
        if native_input {
            assert_eq!(cost["netSellAmountEstimate"], (input + fee).to_string());
            assert!(cost["netBuyAmountEstimate"].is_null());
            assert_eq!(
                cost["actualPayerNativeDelta"],
                (-i128::from(input) - i128::from(fee) - i128::from(rent)).to_string()
            );
        } else if native_output {
            assert_eq!(
                cost["netBuyAmountEstimate"],
                output
                    .checked_sub(fee)
                    .map_or(Value::Null, |n| json!(n.to_string()))
            );
            assert_eq!(
                cost["actualPayerNativeDelta"],
                (i128::from(output) - i128::from(fee) - i128::from(rent)).to_string()
            );
        } else {
            assert_eq!(cost["tokenValuationStatus"], "UNAVAILABLE");
            assert!(cost["netBuyAmountEstimate"].is_null());
            assert!(cost["netSellAmountEstimate"].is_null());
        }
        if index == 4 {
            assert_eq!(evidence["actualOutput"], "10971");
            assert_eq!(cost["netBuyAmountEstimate"], "5971");
            assert_eq!(quote["minBuyAmount"], "1000");
        }
        if index == 5 {
            assert_eq!(cost["retainedRentDepositNative"], "2039280");
            assert_eq!(cost["netSellAmountEstimate"], "1005000");
        }
        let signed = wallet_worker(
            &bank,
            "sign",
            p["unsignedTransaction"].as_str().unwrap(),
            "ready",
        )
        .await;
        let payload = json!({"signedTransaction":signed["signedTransaction"],"evidenceHash":evidence["evidenceHash"],"confirm":true});
        let submitted = call(&api, &format!("{prefix}/submit"), payload.clone()).await;
        let repeated = call(&api, &format!("{prefix}/submit"), payload).await;
        assert_eq!(submitted["signature"], repeated["signature"]);
        drop(api);
        let restored = xone_quote_api::Api::new(config).unwrap();
        restored.replica.install_baseline(snapshot).unwrap();
        let receipt = call(
            &restored,
            &format!("/v1/transactions/{}", signed["signature"].as_str().unwrap()),
            Value::Null,
        )
        .await;
        assert_eq!(receipt["state"], "FINALIZED");
        let actual = &receipt["settlement"]["costs"];
        assert_eq!(actual["sourceAuthority"], "RPC_TRANSACTION_RECEIPT");
        for key in [
            "netBuyAmountEstimate",
            "netSellAmountEstimate",
            "networkFeeNative",
            "retainedRentDepositNative",
            "actualPayerNativeDelta",
            "tokenValuationStatus",
        ] {
            assert_eq!(actual[key], cost[key], "{index}: {key}");
        }
        assert_eq!(
            bank.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|v| v.as_str() == "sendTransaction")
                .count(),
            1
        );
        if let Ok(folder) = std::env::var("XONE_SOLANA_NATIVE_ECONOMICS_DIR") {
            std::fs::create_dir_all(&folder).unwrap();
            let executed =
                bank.transactions.lock().unwrap()[signed["signature"].as_str().unwrap()].clone();
            std::fs::write(std::path::Path::new(&folder).join(format!("case-{index}.json")),serde_json::to_vec_pretty(&json!({"request":request,"quote":quote,"preparation":p,"evidence":evidence,"receipt":receipt,"signed":signed,"executed":executed})).unwrap()).unwrap();
        }
        task.abort();
    }
}
