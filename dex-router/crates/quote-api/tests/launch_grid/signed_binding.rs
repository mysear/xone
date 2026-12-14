//! Build with a temporary journal, then drop the builder before the first
//! receipt request. Only the initial replica is shared with the fixture.
#[path = "../common/tracked.rs"]
pub mod tracked;
use serde_json::Value;
use std::{fs, path::Path};
use xone_quote_api::Api;

pub fn builder(api: &Api, path: &Path) -> Api {
    let mut cfg = (*api.config).clone();
    cfg.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
    let mut builder = Api::new(cfg).unwrap();
    builder.replica = api.replica.clone();
    builder
}

pub fn saved(api: &Api) -> String {
    fs::read_to_string(&api.config.config.api.transaction_receipt_journal).unwrap()
}

// The browser sends an explicit hop limit. Include it before the quote is
// hashed, leaving the archived reference requests and ordinary runs intact.
pub fn browser_constraints(api: &Api, request: &mut Value) {
    if std::env::var_os("XONE_EVM_REGISTRATION_CHECK").is_some()
        || (request["chainKey"] == "evm:43114"
            && std::env::var_os("XONE_LFJ_PREFLIGHT_DIR").is_some())
    {
        request["constraints"]["maxHops"] = api.config.config.routing.max_hops.into();
    }
}

pub async fn get_json(api: &Api, path: &str) -> Value {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
    let response = api
        .handler()
        .oneshot(
            Request::get(path)
                .header("authorization", format!("Bearer {}", api.config.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert!(response.status().is_success());
    serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap()
}

pub fn registered(api: &Api, before: &str, signed: &Value, response: &Value) -> String {
    let envelope = &response["signedEnvelope"];
    assert_eq!(envelope["bindingPersisted"], true);
    assert_eq!(envelope["transactionHash"], signed["transactionHash"]);
    assert_eq!(response["bindingHash"], signed["bindingHash"]);
    let after = saved(api);
    let appended = after.strip_prefix(before).unwrap();
    assert_eq!(appended.lines().count(), 1);
    let entry: Value = serde_json::from_str(appended).unwrap();
    assert_eq!(entry["receipt"]["schemaVersion"], 12);
    for private in ["signedTransaction", "unsignedTransaction", "signedEnvelope"] {
        assert!(!appended.contains(private));
    }
    let wire = signed["signedTransaction"].as_str().unwrap();
    assert!(!after.contains(&wire[wire.len() - 48..]));
    after
}

// Browser startup may outlast the quote. Finish all live retries first.
pub async fn check_frontend(
    api: &Api,
    (request, quote, funding): (&Value, &Value, Option<&Value>),
    build: &Value,
    signed: &Value,
    checked: &Value,
    response: &Value,
) {
    // Exercise the web client against the exact temporary wallet request.
    // Keep the wire in memory and never print the request on assertion failure.
    if let Some(script) = std::env::var_os("XONE_EVM_REGISTRATION_CHECK") {
        use std::process::{Command, Stdio};
        let options = get_json(api, "/v1/quote-options").await;
        let mut child = Command::new("node")
            .arg(script)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let mut sample = serde_json::json!({
            "options":options, "request":request,
            "quote":quote, "build":build, "signed":signed, "checked":checked, "registered":response
        });
        if let Some(funding) = funding {
            sample["funding"] = funding.clone();
        }
        serde_json::to_writer(child.stdin.take().unwrap(), &sample).unwrap();
        assert!(child.wait().unwrap().success());
    }
}

pub fn recovered(result: &Value, build: &Value, status: &str) {
    assert_eq!(result["status"], status);
    assert_eq!(result["bindingSource"], "SIGNED_BUILD");
    assert_eq!(result["bindingHash"], build["bindingHash"]);
    assert!(build["quoteId"].is_string());
    assert_eq!(result["quoteId"], build["quoteId"]);
    assert_eq!(result["journal"]["recovered"], true);
    let review = &result["registrationReview"];
    let base = result["chainKey"] == "evm:8453";
    let (simulation, fees) = if base {
        (&build["baseSimulation"], &build["opFees"]["estimate"])
    } else {
        (&build["lfjSimulation"], &build["lfjFees"])
    };
    assert_eq!(review["kind"], build["quoteKind"]);
    for field in ["spent", "received"] {
        assert!(simulation[field].is_string());
        assert_eq!(review[field], simulation[field]);
    }
    assert_eq!(review["maxInput"], build["binding"]["max_input"]);
    assert_eq!(review["minOutput"], build["binding"]["min_output"]);
    if build["executionAdapterVersion"] == "xone-base-slipstream/1" {
        let specified = if build["quoteKind"] == "EXACT_OUT" {
            &simulation["received"]
        } else {
            &simulation["spent"]
        };
        assert_eq!(
            review["legs"],
            serde_json::json!([{
                "pool":"0xb2cc224c1c9fee385f8ad6a55b4d94e92359dc59",
                "amount":specified
            }])
        );
    }
    for field in ["nonce", "gasLimit", "maxFeePerGas", "maxPriorityFeePerGas"] {
        assert!(fees[field].is_string());
        assert_eq!(review[field], fees[field]);
    }
    for flag in [
        "quoteVerified",
        "verified",
        "broadcast",
        "submitted",
        "finalized",
    ] {
        assert_eq!(result[flag], false);
    }
    // Only the pending-aware recovery sequence uses the direct UI request.
    // Other cases (e.g. standalone VM proof checks) use a separate journal.
    if result["journal"]["checkPending"] == true
        && std::env::var_os("XONE_EVM_RECONCILIATION_DIR").is_some()
    {
        use std::process::{Command, Stdio};
        let Some(script) = std::env::var_os("XONE_EVM_HISTORY_CHECK") else {
            return;
        };
        let mut child = Command::new("node")
            .arg(script)
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        let sample = serde_json::json!({"direct":true, "receipt":result});
        serde_json::to_writer(child.stdin.take().unwrap(), &sample).unwrap();
        assert!(child.wait().unwrap().success());
    }
}
