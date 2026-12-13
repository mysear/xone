//! Recover signed builds without relying on a caller's local transaction list.
//! The page is a journal snapshot. Only refresh results reflect new RPC reads.
use super::{base_split, err, json, lfj, Api, Instant, Value};
use crate::{
    execution_receipts::SignedBuildSummary, failure, read_execution_request, Bucket, HttpError,
};
use axum::{
    extract::{Request, State},
    http::{HeaderMap, StatusCode},
    Json,
};
use serde::Deserialize;
use std::time::Duration;

const INVALID: &str = "INVALID_RECEIPT_REQUEST";

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PageRequest {
    chain_key: String,
    #[serde(default, deserialize_with = "base_split::binding_digest")]
    after: Option<String>,
    #[serde(default = "default_limit")]
    limit: usize,
    #[serde(default)]
    refresh: bool,
    // Require a JSON object when present, rejecting duplicates before
    // decoding the chain-specific fields. Only omission defaults to null.
    #[serde(default, deserialize_with = "base_split::binding_value")]
    checks: Value,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct BaseChecks {
    pub check_balances: bool,
    pub check_witness: bool,
    pub check_finality: bool,
    pub check_pool_balances: bool,
    pub check_state_proof: bool,
    pub check_token_proof: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct LfjChecks {
    pub check_balances: bool,
    pub check_allowance: bool,
    pub check_witness: bool,
    pub check_finality: bool,
    pub check_state_proof: bool,
    pub check_token_proof: bool,
}

enum Checks {
    Base(BaseChecks),
    Lfj(LfjChecks),
}

// Validate even on empty pages, before reading the journal or sending RPCs.
fn page_checks(chain: &str, refresh: bool, checks: Value) -> Result<Checks, HttpError> {
    let value = match checks {
        Value::Null => json!({}),
        _ if !refresh => return Err(failure(err(INVALID))),
        other => other,
    };
    match chain {
        "evm:8453" => serde_json::from_value(value).map(Checks::Base),
        "evm:43114" => serde_json::from_value(value).map(Checks::Lfj),
        _ => return Err(failure(err(INVALID))),
    }
    .map_err(|_| failure(err(INVALID)))
}

fn default_limit() -> usize {
    4
}

// Keep batch failures local to each row, without emitting RPC bodies or
// internal error strings alongside another transaction's successful result.
fn refresh_error(code: &str) -> Value {
    let safe = match code {
        "EVM_NODE_RECEIPT_MISMATCH"
        | "EVM_NODE_RECEIPT_WITNESS_MISMATCH"
        | "EVM_NODE_RECEIPT_BODY_LIMIT"
        | "EVM_RPC_WRONG_GENESIS"
        | "RECEIPT_JOURNAL_CONFLICT"
        | "RECEIPT_JOURNAL_UNAVAILABLE"
        | "RECEIPT_JOURNAL_LIMIT"
        | "TRANSACTION_RPC_UNAVAILABLE"
        | "TRANSACTION_RPC_INVALID"
        | "TRANSACTION_RPC_LIMIT"
        | "EXECUTION_ADAPTER_UNSUPPORTED"
        | "PREPARATION_RPC_NOT_CONFIGURED"
        | "BASE_RECEIPT_WITNESS_CONFIG"
        | "LFJ_RECEIPT_WITNESS_CONFIG"
        | "SIMULATION_TIMEOUT" => code,
        _ => "EVM_RECEIPT_REFRESH_FAILED",
    };
    json!({"error":safe})
}

async fn refresh(api: &Api, checks: &Checks, row: &SignedBuildSummary, deadline: Instant) -> Value {
    let observe = async {
        match checks {
            Checks::Base(options) => base_split::refresh(api, row, deadline, options).await,
            Checks::Lfj(options) => lfj::refresh(api, row, deadline, options).await,
        }
    };
    match tokio::time::timeout_at(deadline.into(), observe).await {
        Err(_) => refresh_error("SIMULATION_TIMEOUT"),
        Ok(Err(e)) => refresh_error(&e.0),
        Ok(Ok(result)) => json!({
            "status":result["status"],
            "revision":result["journal"]["revision"],
            "reorganizations":result["journal"]["reorganizations"]
        }),
    }
}

// Fast reads release their unused time to the rest of the page.
fn refresh_share(remaining: Duration, unattempted: usize) -> Result<Duration, &'static str> {
    let share = remaining / unattempted as u32;
    if share.is_zero() {
        Err("SIMULATION_TIMEOUT")
    } else {
        Ok(share)
    }
}

fn page_result(
    chain: &str,
    items: Vec<Value>,
    next: Option<String>,
    stopped: Option<&str>,
) -> Result<Json<Value>, HttpError> {
    // Never advance past an unattempted row, even on the last journal page.
    let cursor = if stopped.is_some() {
        Some(
            items
                .last()
                .and_then(|row| row["transactionHash"].as_str())
                .ok_or_else(|| failure(err("BUDGET_EXHAUSTED")))?,
        )
    } else {
        next.as_deref()
    };
    Ok(Json(json!({
        "chainKey":chain, "items":items, "nextAfter":cursor, "stopped":stopped
    })))
}

pub(crate) async fn page(
    State(api): State<Api>,
    headers: HeaderMap,
    request: Request,
) -> std::result::Result<Json<Value>, HttpError> {
    let deadline =
        Instant::now() + Duration::from_millis(api.config.config.simulation.timeout_ms.min(60_000));
    api.admit_admin(&headers, Bucket::Simulation)?;
    let req: PageRequest = read_execution_request(&api, request, deadline, INVALID).await?;
    let checks = page_checks(&req.chain_key, req.refresh, req.checks)?;
    let chain = api
        .config
        .config
        .chains
        .iter()
        .find(|c| c.key == req.chain_key)
        .ok_or_else(|| failure(err("CHAIN_NOT_FOUND")))?;
    let journal = api
        .receipts
        .as_ref()
        .ok_or_else(|| failure(err("RECEIPT_JOURNAL_UNAVAILABLE")))?;
    // Never hold the journal mutex across an RPC or a quota check.
    let (rows, next) = journal
        .lock()
        .map_err(|_| failure(err("RECEIPT_LOCK")))?
        .signed_build_page(
            &req.chain_key,
            &chain.genesis_hash,
            req.after.as_deref(),
            req.limit,
        )
        .map_err(failure)?;
    let _permit = if req.refresh && !rows.is_empty() {
        Some(
            api.permits
                .clone()
                .try_acquire_owned()
                .map_err(|_| failure(err("RATE_LIMITED")))?,
        )
    } else {
        None
    };
    let mut items = Vec::with_capacity(rows.len());
    for (i, row) in rows.iter().enumerate() {
        let mut item = json!(row);
        item["refresh"] = Value::Null;
        if req.refresh {
            let now = Instant::now();
            let share = match refresh_share(deadline.saturating_duration_since(now), rows.len() - i)
            {
                Ok(share) => share,
                Err(reason) => return page_result(&req.chain_key, items, next, Some(reason)),
            };
            // The initial admission covers the first refresh.
            if i > 0 {
                if let Err(e) = api.admit_admin(&headers, Bucket::Simulation) {
                    if e.status != StatusCode::TOO_MANY_REQUESTS {
                        return Err(e);
                    }
                    return page_result(&req.chain_key, items, next, Some("RATE_LIMITED"));
                }
            }
            item["refresh"] = refresh(&api, &checks, row, now + share).await;
        }
        items.push(item);
    }
    page_result(&req.chain_key, items, next, None)
}

#[test]
fn checks_require_a_unique_object_and_a_matching_refresh() {
    for raw in [
        r#"null"#,
        r#"[]"#,
        r#"{"checkBalances":null}"#,
        r#"{"checkBalances":true,"checkBalances":false}"#,
    ] {
        let body = format!(r#"{{"chainKey":"evm:8453","refresh":true,"checks":{raw}}}"#);
        assert!(serde_json::from_str::<PageRequest>(&body).is_err(), "{raw}");
    }
    for chain in ["evm:8453", "evm:43114"] {
        let req: PageRequest = serde_json::from_value(json!({"chainKey":chain})).unwrap();
        assert!(page_checks(chain, false, req.checks).is_ok());
        assert!(page_checks(chain, true, json!({"checkFinality":true})).is_ok());
        assert!(page_checks(chain, true, json!({"checkStateProof":true})).is_ok());
        assert!(page_checks(chain, true, json!({"checkTokenProof":true})).is_ok());
        assert!(page_checks(chain, false, json!({})).is_err());
        for bad in [
            json!({"checkPending":false}),
            json!({"checkWitness":"true"}),
            json!({"checkBalances":1}),
        ] {
            assert!(page_checks(chain, true, bad).is_err());
        }
    }
    let base = json!({"checkPoolBalances":false});
    assert!(page_checks("evm:8453", true, base.clone()).is_ok());
    assert!(page_checks("evm:43114", true, base).is_err());
    let lfj = json!({"checkAllowance":false});
    assert!(page_checks("evm:43114", true, lfj.clone()).is_ok());
    assert!(page_checks("evm:8453", true, lfj).is_err());
}

#[test]
fn timeout_before_first_refresh_is_not_an_empty_last_page() {
    let stop = refresh_share(Duration::ZERO, 4).unwrap_err();
    let error = page_result("evm:8453", vec![], None, Some(stop)).unwrap_err();
    assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(error.body["error"], "BUDGET_EXHAUSTED");
}

#[test]
fn timeout_mid_page_resumes_after_last_attempt_even_on_final_page() {
    assert_eq!(
        refresh_share(Duration::from_millis(30), 3),
        Ok(Duration::from_millis(10))
    );
    let stop = refresh_share(Duration::ZERO, 2).unwrap_err();
    let attempted = json!({"transactionHash":"first", "refresh":{"error":"SIMULATION_TIMEOUT"}});
    for next in [None, Some("third".to_owned())] {
        let Json(result) =
            page_result("evm:43114", vec![attempted.clone()], next, Some(stop)).unwrap();
        assert_eq!(result["items"], json!([attempted]));
        assert_eq!(result["stopped"], "SIMULATION_TIMEOUT");
        assert_eq!(result["nextAfter"], "first");
    }
}
