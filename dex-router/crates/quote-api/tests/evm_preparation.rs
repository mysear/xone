#[path = "support/evm_bank.rs"]
mod bank;
#[path = "support/prepared_signing.rs"]
mod prepared_signing;
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use bank::{setup, source};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_quote_api::Api;

async fn capture(api: &Api, name: &str, request: &Value, quote: &Value, prepared: &Value) {
    let limit = if quote["kind"] == "EXACT_OUT" {
        &quote["maxSellAmount"]
    } else {
        &quote["sellAmount"]
    };
    assert_eq!(prepared["inputLimit"], *limit);
    assert_eq!(prepared["requiredInput"], quote["consumedIn"]);
    assert_eq!(prepared["callerApproval"]["requiredInput"], *limit);
    assert_eq!(
        prepared["callerApproval"]["scope"],
        "CALLER_ERC20_ALLOWANCE_FOR_INPUT_LIMIT"
    );
    assert_eq!(prepared["bindingHash"], prepared["binding"]["binding_hash"]);
    assert_eq!(
        prepared["executionBindingHash"],
        quote["executionBindingHash"]
    );
    assert_eq!(
        prepared["costsHash"],
        xone_domain::hash(&quote["costs"]).unwrap()
    );
    assert_eq!(
        prepared["executorFee"],
        json!({"amount":"0","recipient":null})
    );
    let response = api
        .handler()
        .oneshot(
            Request::builder()
                .uri("/v1/quote-options")
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let options: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    let chain = &options["chains"][0];
    assert_eq!(chain["viewId"], quote["quoteViewId"]);
    assert_eq!(
        chain["evmPoolStateHash"],
        prepared["binding"]["pool_state_hash"]
    );
    assert_eq!(
        chain["pools"][0]["execution"]["evmRouter"]["executor"],
        prepared["binding"]["executor"]
    );
    if let Some(dir) = std::env::var_os("XONE_API_EVM_PREPARATION_DIR") {
        let path = std::path::PathBuf::from(dir).join(format!("{name}.json"));
        serde_json::to_writer(
            std::fs::File::create_new(path).unwrap(),
            &json!({
                "chain":chain, "request":request, "quote":quote, "prepared":prepared,
                "fees":source::request(), "caller":request["caller"]
            }),
        )
        .unwrap();
    }
}
async fn call(api: &Api, id: &str, payload: Value, authorized: bool) -> (StatusCode, Value) {
    post(
        api,
        &format!("/v1/quotes/{id}/prepare-evm"),
        payload.to_string(),
        authorized,
    )
    .await
}

async fn post(api: &Api, uri: &str, payload: String, authorized: bool) -> (StatusCode, Value) {
    let mut request = Request::builder()
        .method("POST")
        .uri(uri)
        .header("content-type", "application/json");
    if authorized {
        request = request.header("authorization", format!("Bearer {}", api.config.token));
    }
    let response = api
        .handler()
        .oneshot(request.body(Body::from(payload)).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let json = serde_json::from_slice(
        &to_bytes(response.into_body(), 16 * 1024 * 1024)
            .await
            .unwrap(),
    )
    .unwrap();
    (status, json)
}

#[tokio::test]
async fn verify_prepared_envelope_requires_current_template_and_caller_without_rpc() {
    use prepared_signing::{identity, signed_request};

    let (key, caller) = identity();
    for exact_out in [false, true] {
        let (api, mut snapshot, mut request, observations, task) = setup("ready").await;
        request["caller"] = json!(caller);
        let mut q = api
            .quote(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        if exact_out {
            request["kind"] = "EXACT_OUT".into();
            request["buyAmount"] = q["grossBuyAmount"].clone();
            request["maxSellAmount"] = format!("{}0", q["sellAmount"].as_str().unwrap()).into();
            request.as_object_mut().unwrap().remove("sellAmount");
            q = api
                .quote_exact_out(serde_json::from_value(request).unwrap())
                .await
                .unwrap();
        }
        let id = q["quoteId"].as_str().unwrap();
        let uri = |p: &Value| {
            format!(
                "/v1/quotes/{id}/preparations/{}/verify-evm",
                p["preparationHash"].as_str().unwrap()
            )
        };
        let mut fees = source::request();
        let (status, p) = call(&api, id, json!(fees), true).await;
        assert_eq!(status, StatusCode::OK);
        let path = uri(&p);
        let signed = signed_request(&p, &key);
        let body = signed.to_string();
        let count = observations.lock().unwrap().len();
        assert_eq!(
            post(&api, &path, body.clone(), false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, verified) = post(&api, &path, body.clone(), true).await;
        assert_eq!(status, StatusCode::OK);
        let expected = json!({
            "quoteId":id, "preparationHash":p["preparationHash"],
            "transactionHash":signed["transactionHash"], "signer":caller,
            "signatureVerified":true, "templateMatched":true,
            "submitted":false, "productionReady":false
        });
        assert!(verified == expected);

        let mut wrong_hash = signed.clone();
        wrong_hash["transactionHash"] = format!("0x{}", "ab".repeat(32)).into();
        for invalid in [wrong_hash, signed_request(&p, &identity().0)] {
            let (status, rejected) = post(&api, &path, invalid.to_string(), true).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(rejected["error"], "EVM_PREPARATION_SIGNED_MISMATCH");
        }
        // A valid Router02 signature cannot enter the Pancake journal.
        for extra in [
            r#""submit":true"#,
            r#""transactionHash":"duplicate""#,
            r#""persistBinding":true"#,
        ] {
            let invalid = format!("{{{extra},{}", &body[1..]);
            let (status, rejected) = post(&api, &path, invalid, true).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(rejected["error"], "EVM_PREPARATION_REQUEST_INVALID");
        }
        assert_eq!(observations.lock().unwrap().len(), count);

        // A genuine signature on the old fee envelope cannot authorize the replacement.
        fees.gas_limit -= 1;
        let (status, replacement) = call(&api, id, json!(fees), true).await;
        assert_eq!(status, StatusCode::OK);
        let count = observations.lock().unwrap().len();
        let current = uri(&replacement);
        assert_ne!(path, current);
        let (_, rejected) = post(&api, &path, body.clone(), true).await;
        assert_eq!(rejected["error"], "EVM_PREPARATION_UNKNOWN_OR_REPLACED");
        let (_, rejected) = post(&api, &current, body, true).await;
        assert_eq!(rejected["error"], "EVM_PREPARATION_SIGNED_MISMATCH");
        let updated = signed_request(&replacement, &key).to_string();
        assert_eq!(
            post(&api, &current, updated.clone(), true).await.0,
            StatusCode::OK
        );
        snapshot.reference.online_generation += 1;
        snapshot.reference.journal_seq += 1;
        api.replica.install_baseline(snapshot).unwrap();
        let (status, rejected) = post(&api, &current, updated, true).await;
        assert_ne!(status, StatusCode::OK);
        assert!(matches!(
            rejected["error"].as_str(),
            Some("SNAPSHOT_REORGED" | "QUOTE_STATE_CHANGED")
        ));
        assert_eq!(observations.lock().unwrap().len(), count);
        task.abort();
    }
}

#[tokio::test]
async fn explicit_evm_preparation_binds_quote_view_and_downloadable_wire() {
    let (api, _, request, observations, task) = setup("ready").await;
    let q = api
        .quote(serde_json::from_value(request.clone()).unwrap())
        .await
        .unwrap();
    let payload = serde_json::to_value(source::request()).unwrap();
    let (status, p) = call(&api, q["quoteId"].as_str().unwrap(), payload, true).await;
    task.abort();
    assert_eq!(status, StatusCode::OK, "{p}");
    assert_eq!(p["ready"], true);
    capture(&api, "exact-in", &request, &q, &p).await;
    assert_eq!(p["callerApproval"]["status"], "SUFFICIENT");
    assert_eq!(p["callerApproval"]["additionalApprovalNative"], "0");
    assert_eq!(
        p["callerApproval"]["bindingHash"],
        p["component"]["binding_hash"]
    );
    assert_eq!(p["quoteId"], q["quoteId"]);
    assert_eq!(p["quoteViewId"], q["quoteViewId"]);
    assert_eq!(p["snapshotRef"], q["snapshotRef"]);
    assert_eq!(p["signed"], false);
    assert_eq!(p["submitted"], false);
    assert_eq!(p["independentExecutionVerified"], false);
    assert!(p["unsignedTransaction"]
        .as_str()
        .unwrap()
        .starts_with("0x02"));
    assert_eq!(p["transaction"]["chainId"], "0x7a69");
    let _: xone_execution_preparation::evm::Preparation =
        serde_json::from_value(p["component"].clone()).unwrap();
    let mut component = p["component"].clone();
    let committed = component
        .as_object_mut()
        .unwrap()
        .remove("preparation_hash")
        .unwrap();
    assert_eq!(committed, xone_domain::hash(&component).unwrap());
    let mut rpc = p["rpcPreparation"].clone();
    let rpc_hash = rpc
        .as_object_mut()
        .unwrap()
        .remove("rpc_preparation_hash")
        .unwrap();
    assert_eq!(rpc_hash, xone_domain::hash(&rpc).unwrap());
    assert_eq!(rpc["component"], p["component"]);

    let mut expected = p.clone();
    let h = expected
        .as_object_mut()
        .unwrap()
        .remove("preparationHash")
        .unwrap();
    assert_eq!(h, xone_domain::hash(&expected).unwrap());
    assert!(observations.lock().unwrap().len() > 25);
}
#[tokio::test]
async fn evm_preparation_rechecks_the_quote_head_before_reading_transaction_state() {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    let (fixture_api, snapshot, mut request, observations, rpc_task) = setup("ready").await;
    let advance = Arc::new(AtomicBool::new(false));
    let bank = snapshot.reference.clone();
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get({
            let advance = advance.clone();
            move || {
                let bank = bank.clone();
                let advance = advance.load(Ordering::SeqCst);
                async move {
                    let mut head = bank.block.clone();
                    if advance {
                        head.number_or_slot += 1;
                        head.parent_hash = head.hash;
                        head.hash = format!("0x{}", "23".repeat(32));
                    }
                    let now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_millis() as u64;
                    axum::Json(json!({"snapshotRef":bank,"observedHead":head,"observedAtMs":now}))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = fixture_api.config.as_ref().clone();
    config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let owner_task = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    request["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":0});
    let quote = api
        .quote(serde_json::from_value(request).unwrap())
        .await
        .unwrap();
    let id = quote["quoteId"].as_str().unwrap();
    let payload = serde_json::to_value(source::request()).unwrap();

    advance.store(true, Ordering::SeqCst);
    let (status, rejected) = call(&api, id, payload.clone(), true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{rejected}");
    assert_eq!(rejected["error"], "STATE_TOO_OLD");
    assert!(observations.lock().unwrap().is_empty());

    advance.store(false, Ordering::SeqCst);
    let (status, prepared) = call(&api, id, payload, true).await;
    assert_eq!(status, StatusCode::OK, "{prepared}");
    assert_eq!(prepared["ready"], true);
    rpc_task.abort();
    owner_task.abort();
}

#[tokio::test]
async fn evm_prepare_auth_unknown_context_and_reorg_do_not_call_rpc() {
    let (api, mut snapshot, request, observations, task) = setup("ready").await;
    let q = api
        .quote(serde_json::from_value(request).unwrap())
        .await
        .unwrap();
    let id = q["quoteId"].as_str().unwrap();
    let payload = serde_json::to_value(source::request()).unwrap();
    let (status, _) = call(&api, id, payload.clone(), false).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = call(&api, "missing", payload.clone(), true).await;
    assert_ne!(status, StatusCode::OK);
    let mut bad = payload.clone();
    bad["gas_limit"] = json!(700000);
    let (status, _) = call(&api, id, bad, true).await;
    assert_ne!(status, StatusCode::OK);
    snapshot.reference.online_generation += 1;
    snapshot.reference.journal_seq += 1;
    api.replica.install_baseline(snapshot).unwrap();
    let (status, p) = call(&api, id, payload, true).await;
    assert_ne!(status, StatusCode::OK);
    assert!(matches!(
        p["error"].as_str(),
        Some("SNAPSHOT_REORGED" | "QUOTE_STATE_CHANGED")
    ));
    assert!(observations.lock().unwrap().is_empty());
    task.abort();
}
#[tokio::test]
async fn evm_rpc_rejection_and_funding_blockers_preserve_api_semantics() {
    for mode in [
        "wrong_chain",
        "reserves",
        "nonce_changed",
        "funding",
        "allowance",
    ] {
        let (api, _, request, _, task) = setup(mode).await;
        let q = api
            .quote(serde_json::from_value(request.clone()).unwrap())
            .await
            .unwrap();
        let (status, p) = call(
            &api,
            q["quoteId"].as_str().unwrap(),
            serde_json::to_value(source::request()).unwrap(),
            true,
        )
        .await;
        task.abort();
        if matches!(mode, "funding" | "allowance") {
            assert_eq!(status, StatusCode::OK, "{p}");
            assert_eq!(p["ready"], false);
            if mode == "allowance" {
                capture(&api, "blocked", &request, &q, &p).await;
                assert_eq!(p["callerApproval"]["status"], "APPROVAL_REQUIRED");
                assert_eq!(p["callerApproval"]["observedAllowance"], "0");
                assert!(p["callerApproval"]["additionalApprovalNative"].is_null());
            }
            assert!(p["unsignedTransaction"].is_null());
            assert!(p["transaction"].is_null());
        } else {
            assert_ne!(status, StatusCode::OK, "{p}");
            assert!(p["unsignedTransaction"].is_null());
        }
    }
}
#[tokio::test]
async fn exact_output_preparation_uses_its_own_target_and_maximum_input() {
    let (api, _, mut request, _, task) = setup("ready").await;
    let q = api
        .quote(serde_json::from_value(request.clone()).unwrap())
        .await
        .unwrap();
    request["kind"] = "EXACT_OUT".into();
    request["buyAmount"] = q["grossBuyAmount"].clone();
    request["maxSellAmount"] = format!("{}0", q["sellAmount"].as_str().unwrap()).into();
    request.as_object_mut().unwrap().remove("sellAmount");
    let quote = api
        .quote_exact_out(serde_json::from_value(request.clone()).unwrap())
        .await
        .unwrap();
    let (status, p) = call(
        &api,
        quote["quoteId"].as_str().unwrap(),
        serde_json::to_value(source::request()).unwrap(),
        true,
    )
    .await;
    task.abort();
    assert_eq!(status, StatusCode::OK, "{p}");
    assert_eq!(p["quoteKind"], "EXACT_OUT");
    assert!(quote["maxSellAmount"] != quote["requiredSellAmount"]);
    assert_eq!(p["ready"], true);
    assert_eq!(p["requiredInput"], quote["requiredSellAmount"]);
    assert_eq!(
        p["component"]["preparation"]["required_input"],
        quote["maxSellAmount"]
    );
    capture(&api, "exact-out", &request, &quote, &p).await;
    let _: xone_execution_preparation::evm::ExactOutPreparation =
        serde_json::from_value(p["component"].clone()).unwrap();
    let mut component = p["component"].clone();
    let committed = component
        .as_object_mut()
        .unwrap()
        .remove("exact_out_preparation_hash")
        .unwrap();
    assert_eq!(committed, xone_domain::hash(&component).unwrap());

    assert_eq!(p["component"]["target_output"], quote["grossBuyAmount"]);
    assert_eq!(p["requiredInput"], quote["requiredSellAmount"]);
    assert!(p["transaction"]["data"]
        .as_str()
        .unwrap()
        .starts_with("0x8803dbee"));
}
