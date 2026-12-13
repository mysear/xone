//! Expose the same ephemeral signature through the pending RPCs, then mine it.
use super::{
    hex_num, mined,
    proofs::query,
    Api, Archive, Case, Observation, Scenario,
    Scenario::{Absent, Found, MissingWire, Pending, PendingRace},
};
use alloy_primitives::keccak256;
use serde_json::{json, Value};
use std::{fs, sync::Arc};

fn observation(archive: &Archive, case: &Case, row: &Value) -> Observation {
    // A replacement execution has a distinct state root even when the
    // receipt root is deferred to a later Helicon settlement header.
    let mode = if row["receipt"]["status"] == "0x0" {
        Scenario::Replacement
    } else {
        Found
    };
    let mut obs = mined(archive, case, row, mode, None);
    let tx = &case.latest["transaction"];
    let cap = case.latest["lfjFees"]["maxFeePerGas"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    obs.pending = json!({
        "hash":obs.receipt["transactionHash"], "from":tx["from"], "to":tx["to"],
        "type":"0x2", "chainId":"0xa86a", "input":tx["data"], "value":"0x0",
        "nonce":"0x9", "gas":hex_num(600_000), "maxFeePerGas":hex_num(cap),
        "maxPriorityFeePerGas":hex_num(100_000_000), "accessList":[],
        "blockHash":null, "blockNumber":null, "transactionIndex":null
    });
    obs
}

fn verify(case: &Case, result: &Value) {
    assert_eq!(result["status"], "PENDING");
    assert_eq!(
        result["bindingHash"],
        case.latest["binding"]["binding_hash"]
    );
    assert_eq!(
        result["pending"],
        json!({
            "nonce":"9", "gasLimit":"600000", "maxPriorityFeePerGas":"100000000",
            "maxFeePerGas":case.latest["lfjFees"]["maxFeePerGas"]
        })
    );
    for key in [
        "settlement",
        "blockHash",
        "blockNumber",
        "transactionIndex",
        "receiptCommitment",
    ] {
        assert!(result[key].is_null(), "{key}");
    }
    for key in [
        "verified",
        "balancesVerified",
        "quoteVerified",
        "finalized",
        "submitted",
        "broadcast",
    ] {
        assert_eq!(result[key], false, "{key}");
    }
}

async fn journal(api: &Api, archive: &Archive, case: &Case, row: &Value) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending");
    let binding = &case.latest["binding"];
    let mut last = String::new();
    // Upgrade a plain absence, reopen for every check, then alternate
    // inclusion with mempool observations. Only lost inclusions count.
    for (i, (mode, outcome, status, revision, reorg)) in [
        (Pending, "success", "NOT_OBSERVED", 1, 0),
        (Pending, "success", "PENDING", 2, 0),
        (Pending, "success", "PENDING", 2, 0),
        (MissingWire, "success", "ERROR", 2, 0),
        (Absent, "success", "NOT_OBSERVED", 3, 0),
        (Pending, "success", "PENDING", 4, 0),
        (Found, "success", "SUCCESS", 5, 0),
        (Pending, "success", "PENDING", 6, 1),
        (Found, "revert", "REVERTED", 7, 1),
        (Found, "revert", "REVERTED", 7, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let obs = Arc::new(observation(archive, case, &row[outcome]));
        let mut body = json!({"transactionHash":obs.receipt["transactionHash"],
            "persist":true, "checkPending":i==1});
        if i == 0 {
            body["binding"] = binding.clone();
        } else {
            body["bindingHash"] = binding["binding_hash"].clone();
        }
        let (http, result) = query(api, obs.clone(), [mode; 2], body, Some(&path)).await;
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved.lines().count(),
            revision,
            "step {i} {}",
            result["error"]
        );
        assert!(!saved.contains(&obs.raw[obs.raw.len() - 48..]));
        if last.lines().count() == revision {
            assert!(last == saved);
        }
        last = saved;
        if mode == MissingWire {
            assert_eq!(http, 422);
            assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
            continue;
        }
        assert_eq!(http, 200, "step {i} {}", result["error"]);
        assert_eq!(result["status"], status);
        assert_eq!(result["journal"]["revision"], revision);
        assert_eq!(result["journal"]["reorganizations"], reorg);
        assert_eq!(result["journal"]["recovered"], i != 0);
        assert_eq!(result["journal"]["checkPending"], i != 0);
        if status == "PENDING" {
            verify(case, &result);
        } else {
            assert!(result["pending"].is_null());
        }
    }
}

async fn reject(api: &Api, obs: Observation, binding: &Value, modes: [Scenario; 2], option: &str) {
    let mut body = json!({"transactionHash":obs.receipt["transactionHash"],
        "binding":binding, "checkPending":true});
    body[option] = json!(true);
    let (status, result) = query(api, Arc::new(obs), modes, body, None).await;
    assert_eq!(status, 422, "{modes:?} {option} {}", result["error"]);
    assert_eq!(
        result["error"],
        if modes[0] == modes[1] {
            "EVM_NODE_RECEIPT_MISMATCH"
        } else {
            "EVM_NODE_RECEIPT_WITNESS_MISMATCH"
        }
    );
}

async fn tracked_checks(
    api: &Api,
    archive: &Archive,
    case: &Case,
    success: &Value,
    path: &std::path::Path,
    genesis: &str,
) {
    use super::{serve, Scenario::*};
    use crate::signed_binding::tracked;
    let mut obs = observation(archive, case, success);
    super::proofs::attach(&mut obs, archive, success, Found);
    let obs = Arc::new(obs);
    let primary = serve(obs.clone(), Found).await;
    let enable = json!({"checkTokenProof":true,"checkFinality":true});
    let disabled = json!({"checkBalances":false,"checkWitness":false,"checkAllowance":false,
        "checkStateProof":false,"checkTokenProof":false,"checkFinality":false});
    // The first hash is still REGISTERED. Reject invalid upgrades both
    // before and after a successful refresh, reopening the journal each time.
    for (mode, checks) in [
        (
            BadNative,
            Some(json!({"checkBalances":true,"checkWitness":true})),
        ),
        (
            AlteredProof,
            Some(json!({"checkStateProof":true,"checkWitness":true})),
        ),
        (Found, Some(enable)),
        (BadAllowance, Some(json!({"checkAllowance":true}))),
        (Found, Some(json!({"checkAllowance":true}))),
        (BadAllowance, Some(disabled)),
        (AlteredStorageNode, None),
        (ShortFinality, None),
        (Found, None),
    ] {
        let witness = serve(obs.clone(), mode).await;
        let fresh = tracked::reopen(api, path, genesis, &primary.url, &witness.url);
        let before = fs::read(path).unwrap();
        let mut request = json!({"refresh":true,"limit":1});
        let request_without_checks = checks.is_none();
        let upgrade = checks.as_ref().is_some_and(|c| c["checkAllowance"] == true);
        if let Some(checks) = checks {
            request["checks"] = checks;
        }
        let page = tracked::page(&fresh, request).await;
        let item = &page["items"][0];
        assert_eq!(item["transactionHash"], obs.receipt["transactionHash"]);
        let result = &item["refresh"];
        if mode != Found {
            assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH", "{mode:?}");
        } else {
            assert_eq!(result["status"], "SUCCESS", "{mode:?} {}", result["error"]);
            let revision = if item["status"] == "REGISTERED" { 1 } else { 2 };
            assert_eq!(result["revision"], revision);
        }
        if mode != Found || (item["status"] == "SUCCESS" && !upgrade) {
            assert!(fs::read(path).unwrap() == before);
        }
        if mode == Found && request_without_checks {
            tracked::check_frontend_proofs(&fresh).await;
        }
    }
    let resume = json!({"transactionHash":obs.receipt["transactionHash"],
        "bindingHash":case.latest["bindingHash"], "persist":true});
    let (status, result) = query(api, obs.clone(), [Found; 2], resume, Some(path)).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["journal"]["revision"], 2);
    obs.accounts.verify_allowance(&result);
    for flag in [
        "checkAllowance",
        "checkBalances",
        "checkWitness",
        "checkFinality",
        "checkStateProof",
        "checkTokenProof",
        "checkPending",
        "recovered",
    ] {
        assert_eq!(result["journal"][flag], true, "{flag}");
    }
    println!("LFJ tracked checks: dual finality, state, token and allowance proofs retained after restart");
}

async fn tracked_swaps(
    api: &Api,
    archive: &Archive,
    cases: &[Case],
    rows: &[Value],
    journal: &std::path::Path,
) {
    use super::{post, respond, serve, AtomicUsize, Json, Node, Ordering, Router, TENANT};
    use crate::signed_binding::tracked;
    // Work on an independent copy so the existing direct recovery check
    // still opens a journal containing only the original signed builds.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tracked");
    fs::copy(journal, &path).unwrap();
    let mut swaps: Vec<_> = cases
        .iter()
        .zip(rows)
        .map(|(case, row)| {
            let obs = Arc::new(observation(archive, case, &row["success"]));
            let tx = obs.receipt["transactionHash"].as_str().unwrap().to_owned();
            ((tx, &case.latest), obs)
        })
        .collect();
    swaps.sort_by(|((a, _), _), ((b, _), _)| a.cmp(b));
    let (expected, observations): (Vec<_>, Vec<_>) = swaps.into_iter().unzip();
    let genesis = format!("0x{}", "ab".repeat(32));
    // The first pending transaction has no wire. The next one must still
    // reach its own RPC and update its own journal entry in the same batch.
    let first = observations[0].clone();
    let second = observations[1].clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let stub = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            count.fetch_add(1, Ordering::Relaxed);
            let result = if req["params"][0] == second.receipt["transactionHash"] {
                respond(&second, Pending, &count, req)
            } else {
                respond(&first, MissingWire, &count, req)
            };
            async move { result }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let node = Node { url, reads, task };
    let fresh = tracked::reopen(api, &path, &genesis, &node.url, "");
    tracked::registered(&fresh, TENANT, &expected).await;
    let invalid =
        json!({"chainKey":"evm:43114","refresh":true,"checks":{"checkPoolBalances":false}});
    let error = tracked::request(&fresh, &fresh.config.token, invalid, 400).await;
    assert_eq!(error["error"], "INVALID_RECEIPT_REQUEST");
    assert_eq!(node.reads.load(Ordering::Relaxed), 0);
    let page = tracked::page(&fresh, json!({"refresh":true,"limit":2})).await;
    assert_eq!(
        page["items"][0]["refresh"]["error"],
        "EVM_NODE_RECEIPT_MISMATCH"
    );
    assert_eq!(page["items"][1]["refresh"]["status"], "PENDING");
    assert_eq!(page["nextAfter"], expected[1].0);
    assert_eq!(
        crate::signed_binding::saved(&fresh).lines().count(),
        cases.len() + 1
    );
    drop(fresh);
    let included = serve(observations[1].clone(), Found).await;
    let fresh = tracked::reopen(api, &path, &genesis, &included.url, "");
    let page = tracked::page(
        &fresh,
        json!({"refresh":true,"limit":1,"after":expected[0].0}),
    )
    .await;
    let item = &page["items"][0];
    assert_eq!(item["transactionHash"], expected[1].0);
    assert_eq!(item["status"], "PENDING");
    assert_eq!(item["refresh"]["status"], "SUCCESS");
    assert_eq!(item["refresh"]["revision"], 2);
    let page = tracked::page(&fresh, json!({})).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 4);
    assert_eq!(page["items"][0]["status"], "REGISTERED");
    assert_eq!(page["items"][1]["status"], "SUCCESS");
    assert_eq!(page["nextAfter"], expected[3].0);
    tracked::check_frontend(&fresh, &page, 1, false).await;
    drop(fresh);
    let (case, row) = cases
        .iter()
        .zip(rows)
        .find(|(_, row)| row["success"]["receipt"]["transactionHash"] == expected[0].0)
        .unwrap();
    tracked_checks(api, archive, case, &row["success"], &path, &genesis).await;
    // Each refresh consumes quota even when it fails. If the minute changes
    // during the first RPC, repeat in the new window with a fresh copy.
    let mut cursor = None;
    for attempt in 0..2 {
        let quota_path = dir.path().join(format!("quota-{attempt}"));
        fs::copy(journal, &quota_path).unwrap();
        let mut limited = tracked::reopen(api, &quota_path, &genesis, &node.url, "");
        Arc::make_mut(&mut limited.config)
            .config
            .api
            .requests_per_minute = 1;
        let body = json!({"chainKey":"evm:43114","refresh":true,"limit":2});
        let partial = tracked::request(&limited, &limited.config.token, body, 200).await;
        if partial["stopped"].is_null() && partial["items"].as_array().unwrap().len() == 2 {
            continue;
        }
        assert_eq!(partial["stopped"], "RATE_LIMITED");
        assert_eq!(partial["items"].as_array().unwrap().len(), 1);
        assert_eq!(partial["nextAfter"], expected[0].0);
        cursor = Some((partial["nextAfter"].clone(), quota_path));
        break;
    }
    let (after, quota_path) = cursor.unwrap();
    let resumed = tracked::reopen(api, &quota_path, &genesis, &node.url, "");
    let page = tracked::page(&resumed, json!({"after":after,"limit":1,"refresh":true})).await;
    assert_eq!(page["items"][0]["transactionHash"], expected[1].0);
    assert_eq!(page["items"][0]["status"], "REGISTERED");
    assert_eq!(page["items"][0]["refresh"]["status"], "PENDING");
    println!(
        "LFJ tracked: {} registered, pagination, quota resume, isolated failure, pending and inclusion checked",
        cases.len()
    );
}

pub(super) async fn check(
    api: &Api,
    archive: &Archive,
    cases: &[Case],
    rows: &[Value],
    signed_journal: &std::path::Path,
) {
    tracked_swaps(api, archive, cases, rows, signed_journal).await;
    for (case, row) in cases.iter().zip(rows) {
        let obs = Arc::new(observation(archive, case, &row["success"]));
        let body = json!({"transactionHash":obs.receipt["transactionHash"],
            "binding":case.latest["binding"], "checkPending":true, "checkWitness":true});
        let (status, result) = query(api, obs.clone(), [Pending; 2], body, None).await;
        assert_eq!(status, 200, "{}", result["error"]);
        assert_eq!(result["witness"]["matched"], true);
        verify(case, &result);
        let body = json!({"transactionHash":obs.receipt["transactionHash"], "persist":true,
            "bindingHash":case.latest["bindingHash"], "checkPending":true, "checkWitness":true});
        let before = fs::read(signed_journal).unwrap();
        let mut altered = body.clone();
        altered["bindingHash"] = json!("ab".repeat(32));
        let (status, error) = query(
            api,
            obs.clone(),
            [Pending; 2],
            altered,
            Some(signed_journal),
        )
        .await;
        assert_eq!(status, 409);
        assert_eq!(error["error"], "RECEIPT_JOURNAL_CONFLICT");
        assert!(fs::read(signed_journal).unwrap() == before);
        for (mode, expected) in [(Pending, "PENDING"), (Found, "SUCCESS")] {
            let (status, result) = query(
                api,
                obs.clone(),
                [mode; 2],
                body.clone(),
                Some(signed_journal),
            )
            .await;
            assert_eq!(status, 200, "{}", result["error"]);
            crate::signed_binding::recovered(&result, &case.latest, expected);
        }
        assert!(!fs::read_to_string(signed_journal)
            .unwrap()
            .contains(&obs.raw[obs.raw.len() - 48..]));
    }
    println!(
        "LFJ signed build: {} pending and included swaps restored from hashes only",
        cases.len()
    );
    let case = &cases[0];
    let binding = &case.latest["binding"];
    let build = || observation(archive, case, &rows[0]["success"]);
    for (modes, option) in [
        ([PendingRace; 2], "checkPending"),
        ([MissingWire; 2], "checkPending"),
        ([Pending; 2], "checkTokenProof"),
        ([Pending; 2], "checkFinality"),
        ([Pending, Absent], "checkWitness"),
        ([Pending, Found], "checkWitness"),
    ] {
        reject(api, build(), binding, modes, option).await;
    }
    for key in [
        "hash",
        "from",
        "to",
        "type",
        "chainId",
        "input",
        "value",
        "nonce",
        "gas",
        "maxFeePerGas",
        "maxPriorityFeePerGas",
        "blockHash",
        "blockNumber",
        "transactionIndex",
    ] {
        let mut obs = build();
        obs.pending[key] = json!("0x1");
        reject(api, obs, binding, [Pending; 2], "checkPending").await;
    }
    let mut missing = build();
    missing
        .pending
        .as_object_mut()
        .unwrap()
        .remove("transactionIndex");
    reject(api, missing, binding, [Pending; 2], "checkPending").await;
    let mut access = build();
    access.pending["accessList"] = json!([{"address":access.receipt["to"],"storageKeys":[]}]);
    reject(api, access, binding, [Pending; 2], "checkPending").await;
    // Another valid signed transaction must not stand in for this hash.
    let mut swapped = build();
    swapped.raw = cases[1].signed_transaction.clone();
    reject(api, swapped, binding, [Pending; 2], "checkPending").await;
    // Match both RPC hashes and metadata to a different valid binding.
    // Only recovering the signer and calldata from the wire detects this.
    let mut wrong = build();
    wrong.pending = observation(archive, &cases[1], &rows[1]["success"]).pending;
    wrong.pending["hash"] = wrong.receipt["transactionHash"].clone();
    reject(
        api,
        wrong,
        &cases[1].latest["binding"],
        [Pending; 2],
        "checkPending",
    )
    .await;
    let mut trailing = build();
    trailing.raw.push_str("00");
    let hash = json!(format!(
        "{:#x}",
        keccak256(hex::decode(&trailing.raw[2..]).unwrap())
    ));
    trailing.pending["hash"] = hash.clone();
    trailing.receipt["transactionHash"] = hash;
    reject(api, trailing, binding, [Pending; 2], "checkPending").await;
    journal(api, archive, case, &rows[0]).await;
    println!("LFJ pending: {} signed pairs across two nodes, races, mismatches, restart, inclusion, loss and revert checked", cases.len());
}
