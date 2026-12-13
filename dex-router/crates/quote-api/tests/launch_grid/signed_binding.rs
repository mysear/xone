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

pub fn registered(api: &Api, before: &str, signed: &Value, response: &Value) -> String {
    let envelope = &response["signedEnvelope"];
    assert_eq!(envelope["bindingPersisted"], true);
    assert_eq!(envelope["transactionHash"], signed["transactionHash"]);
    assert_eq!(response["bindingHash"], signed["bindingHash"]);
    let after = saved(api);
    let appended = after.strip_prefix(before).unwrap();
    assert_eq!(appended.lines().count(), 1);
    let wire = signed["signedTransaction"].as_str().unwrap();
    assert!(!after.contains(&wire[wire.len() - 48..]));
    after
}

pub fn recovered(result: &Value, build: &Value, status: &str) {
    assert_eq!(result["status"], status);
    assert_eq!(result["bindingSource"], "SIGNED_BUILD");
    assert_eq!(result["bindingHash"], build["bindingHash"]);
    assert!(build["quoteId"].is_string());
    assert_eq!(result["quoteId"], build["quoteId"]);
    assert_eq!(result["journal"]["recovered"], true);
    for flag in [
        "quoteVerified",
        "verified",
        "broadcast",
        "submitted",
        "finalized",
    ] {
        assert_eq!(result[flag], false);
    }
}
