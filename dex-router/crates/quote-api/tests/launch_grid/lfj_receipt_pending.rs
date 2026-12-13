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

pub(super) async fn check(
    api: &Api,
    archive: &Archive,
    cases: &[Case],
    rows: &[Value],
    signed_journal: &std::path::Path,
) {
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
