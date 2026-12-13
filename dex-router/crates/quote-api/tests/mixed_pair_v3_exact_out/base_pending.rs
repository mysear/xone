//! Track the exact same external swap before inclusion and after a reorg.
use super::{keccak256, post_receipt, Api, Case, Case::*, Head, Mock};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::Arc};

pub(super) fn transaction(mock: &Mock<'_>, case: Case) -> Value {
    if !matches!(
        case,
        Pending | PendingRace | MissingWire | ChangedWire | PendingField(_) | PendingGas(_)
    ) {
        return Value::Null;
    }
    let tx = &mock.build["transaction"];
    let mut value = json!({
        "hash":format!("{:#x}",keccak256(mock.wire)), "type":"0x2", "chainId":"0x2105",
        "from":tx["from"],"to":tx["to"],"input":tx["data"],"value":"0x0","accessList":[],
        "nonce":"0x9","gas":"0x927c0","maxFeePerGas":"0x7","maxPriorityFeePerGas":"0x5",
        "blockHash":null,"blockNumber":null,"transactionIndex":null
    });
    if let PendingGas(gas) = case {
        value["gas"] = json!(format!("0x{gas:x}"));
    }
    if let PendingField(name) = case {
        match name {
            "transactionIndex" => {
                value.as_object_mut().unwrap().remove(name);
            }
            "accessList" => value[name] = json!([{"address":tx["to"],"storageKeys":[]}]),
            _ => value[name] = json!("0x1"),
        }
    }
    value
}

async fn query(
    api: &Api,
    mock: &Mock<'_>,
    cases: [Case; 2],
    body: &Value,
    path: Option<&Path>,
) -> (u16, Value) {
    let [a, b] = cases;
    let first = mock.start(a, Head::Behind, true, None).await;
    let second = mock.start(b, Head::Behind, true, None).await;
    let mut config = (*api.config).clone();
    if let Some(path) = path {
        config.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
    }
    let mut fresh = Api::new(config).unwrap();
    let config = &mut Arc::make_mut(&mut fresh.config).config;
    config.chains[0].rpc_urls = vec![first.url.clone()];
    config.chains[0].genesis_hash = mock.genesis.into();
    config.api.base_receipt_witness_rpc = second.url.clone();
    let (status, result) = post_receipt(&fresh, body, a).await;
    assert!(!result.to_string().contains(&hex::encode(mock.wire)));
    if status == 200 && result["status"] == "PENDING" {
        assert_eq!(
            result["pending"],
            json!({"nonce":"9","gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"})
        );
        for key in ["settlement", "blockNumber", "transactionIndex", "blockHash"] {
            assert!(result[key].is_null(), "{key}");
        }
        for key in [
            "verified",
            "quoteVerified",
            "submitted",
            "broadcast",
            "finalized",
        ] {
            assert_eq!(result[key], false, "{key}");
        }
        let paired = result.get("witness").is_some();
        if paired {
            assert_eq!(
                result["witness"],
                json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":false})
            );
        } else {
            assert!(second.calls.lock().unwrap().is_empty());
        }
        for node in [&first, &second]
            .into_iter()
            .take(if paired { 2 } else { 1 })
        {
            let seen = node.calls.lock().unwrap();
            let calls: Vec<_> = seen
                .iter()
                .map(String::as_str)
                .filter(|m| m.contains("Transaction"))
                .collect();
            assert_eq!(
                calls,
                [
                    "eth_getTransactionReceipt",
                    "eth_getTransactionByHash",
                    "eth_getRawTransactionByHash",
                    "eth_getTransactionReceipt"
                ]
            );
        }
    }
    (status, result)
}

fn request(mock: &Mock<'_>) -> Value {
    json!({"transactionHash":format!("{:#x}",keccak256(mock.wire)),
        "binding":mock.build["binding"],"checkPending":true})
}

async fn tracked_swap(api: &Api, mock: &Mock<'_>, journal: &Path) {
    use crate::signed_binding::tracked;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tracked");
    fs::copy(journal, &path).unwrap();
    let pending = mock.start(Pending, Head::Behind, true, None).await;
    let success = mock.start(Success, Head::Behind, true, None).await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &pending.url, &success.url);
    let hash = format!("{:#x}", keccak256(mock.wire));
    tracked::registered(&fresh, super::BASE_TENANT, &[(hash, mock.build)]).await;
    assert!(pending.calls.lock().unwrap().is_empty());
    let page = tracked::page(&fresh, json!({"refresh":true})).await;
    assert_eq!(page["items"][0]["status"], "REGISTERED");
    assert_eq!(page["items"][0]["refresh"]["status"], "PENDING");
    assert!(success.calls.lock().unwrap().is_empty());
    drop(fresh);
    // Require a witness on this record and then restart. Tracked refresh
    // must retain the check even though the request supplies no flags.
    let mut body = request(mock);
    body["persist"] = json!(true);
    body["checkWitness"] = json!(true);
    let (status, _) = query(api, mock, [Pending; 2], &body, Some(&path)).await;
    assert_eq!(status, 200);
    let fresh = tracked::reopen(api, &path, mock.genesis, &success.url, &pending.url);
    let before = crate::signed_binding::saved(&fresh);
    let page = tracked::page(&fresh, json!({"refresh":true})).await;
    assert_eq!(
        page["items"][0]["refresh"]["error"],
        "EVM_NODE_RECEIPT_WITNESS_MISMATCH"
    );
    assert!(crate::signed_binding::saved(&fresh) == before);
    drop(fresh);
    let witness = mock.start(Success, Head::Behind, true, None).await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &success.url, &witness.url);
    let page = tracked::page(&fresh, json!({"refresh":true})).await;
    let item = &page["items"][0];
    assert_eq!(item["status"], "PENDING");
    assert_eq!(item["refresh"]["status"], "SUCCESS");
    assert_eq!(item["refresh"]["revision"], 3);
    assert!(!witness.calls.lock().unwrap().is_empty());
    tracked::check_frontend(&fresh, &page, 0, true).await;
    println!(
        "Base tracked {}: registered, pending, witness conflict and inclusion checked",
        mock.q["kind"]
    );
}

async fn tracked_pool_checks(api: &Api, mock: &Mock<'_>, journal: &Path) {
    use crate::signed_binding::{saved, tracked};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("tracked-pools");
    fs::copy(journal, &path).unwrap();
    let primary = mock.start(Pending, Head::Behind, true, None).await;
    let witness = mock.start(Pending, Head::Behind, true, None).await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &primary.url, &witness.url);
    let before = saved(&fresh);
    for mut invalid in [
        json!({"checks":{"checkPoolBalances":true}}),
        json!({"refresh":true,"checks":{"unexpected":true}}),
        json!({"refresh":true,"checks":null}),
        json!({"refresh":true,"checks":{"checkPoolBalances":null}}),
        json!({"refresh":true,"checks":{"checkStorageProof":false}}),
    ] {
        invalid["chainKey"] = json!("evm:8453");
        let result = tracked::request(&fresh, &fresh.config.token, invalid, 400).await;
        assert_eq!(result["error"], "INVALID_RECEIPT_REQUEST");
    }
    assert!(saved(&fresh) == before);
    assert!(primary.calls.lock().unwrap().is_empty());
    assert!(witness.calls.lock().unwrap().is_empty());
    let page = tracked::page(
        &fresh,
        json!({"refresh":true,"checks":{"checkPoolBalances":true,"checkWitness":true}}),
    )
    .await;
    let item = &page["items"][0];
    assert_eq!(item["status"], "REGISTERED");
    assert_eq!(item["refresh"]["status"], "PENDING");
    assert_eq!(item["refresh"]["revision"], 1);
    assert!(!witness.calls.lock().unwrap().is_empty());
    drop(fresh);

    // Only the witness misallocates one unit between pools. Detecting this
    // after restart requires both persisted checks, even before first inclusion.
    let success = mock.start(Success, Head::Behind, true, None).await;
    let wrong = mock.start(WrongPoolBalance, Head::Behind, true, None).await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &success.url, &wrong.url);
    let before = saved(&fresh);
    let page = tracked::page(&fresh, json!({"refresh":true})).await;
    let item = &page["items"][0];
    assert_eq!(item["status"], "PENDING");
    assert_eq!(item["refresh"]["error"], "EVM_NODE_RECEIPT_MISMATCH");
    assert!(!wrong.calls.lock().unwrap().is_empty());
    assert!(saved(&fresh) == before);
    drop(fresh);

    let good = mock.start(Success, Head::Behind, true, None).await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &success.url, &good.url);
    let page = tracked::page(&fresh, json!({"refresh":true})).await;
    let item = &page["items"][0];
    assert_eq!(item["status"], "PENDING");
    assert_eq!(item["refresh"]["status"], "SUCCESS");
    assert_eq!(item["refresh"]["revision"], 2);
    assert!(!good.calls.lock().unwrap().is_empty());
    println!(
        "Base tracked {}: pending pool checks, rejected witness allocation and recovery checked",
        mock.q["kind"]
    );
}

pub(super) async fn handoff(api: &Api, mock: &Mock<'_>, path: &Path) {
    tracked_swap(api, mock, path).await;
    tracked_pool_checks(api, mock, path).await;
    let body = json!({"transactionHash":format!("{:#x}",keccak256(mock.wire)),
        "bindingHash":mock.build["bindingHash"],"persist":true,"checkPending":true,"checkWitness":true});
    let before = fs::read(path).unwrap();
    let mut altered = body.clone();
    altered["bindingHash"] = json!("aa".repeat(32));
    let (status, error) = query(api, mock, [Pending; 2], &altered, Some(path)).await;
    assert_eq!(status, 409);
    assert_eq!(error["error"], "RECEIPT_JOURNAL_CONFLICT");
    assert!(fs::read(path).unwrap() == before);
    for (mode, expected) in [(Pending, "PENDING"), (Success, "SUCCESS")] {
        let (status, result) = query(api, mock, [mode; 2], &body, Some(path)).await;
        assert_eq!(status, 200, "{}", result["error"]);
        crate::signed_binding::recovered(&result, mock.build, expected);
    }
    assert!(!fs::read_to_string(path)
        .unwrap()
        .contains(&hex::encode(&mock.wire[mock.wire.len() - 32..])));
    println!(
        "Base signed build {}: restored pending and included from hashes only",
        mock.q["kind"]
    );
}

pub(super) async fn verify(api: &Api, mock: &Mock<'_>, key: &secp256k1::SecretKey) {
    let mut body = request(mock);
    let (status, result) = query(api, mock, [Pending; 2], &body, None).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["status"], "PENDING");
    assert!(result.get("witness").is_none());
    for case in [MissingWire, ChangedWire, PendingRace].into_iter().chain(
        [
            "hash",
            "type",
            "chainId",
            "from",
            "to",
            "input",
            "value",
            "accessList",
            "nonce",
            "gas",
            "maxFeePerGas",
            "maxPriorityFeePerGas",
            "blockHash",
            "blockNumber",
            "transactionIndex",
        ]
        .into_iter()
        .map(PendingField),
    ) {
        let (status, result) = query(api, mock, [case; 2], &body, None).await;
        assert_eq!(status, 422, "{case:?}");
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH", "{case:?}");
    }
    // The transaction hash and RPC metadata now agree with the wrong wire.
    // Only recovering the actual signer detects the substitution.
    let mut wire = mock.wire.to_vec();
    *wire.last_mut().unwrap() ^= 1;
    let altered = Mock {
        wire: &wire,
        ..*mock
    };
    let (status, result) = query(api, &altered, [Pending; 2], &request(&altered), None).await;
    assert_eq!(status, 422);
    assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
    // Valid signatures from the original payer still need sufficient gas
    // for the call and must commit to the unmodified swap calldata.
    for gas in [21_000, 599_999] {
        let mut build = mock.build.clone();
        if gas == 599_999 {
            build["transaction"]["data"] = json!("0x11223344");
        }
        let wire = super::sign_base_fixture(key, &build, 9, gas);
        let signed = Mock {
            wire: &wire,
            ..*mock
        };
        let (status, result) =
            query(api, &signed, [PendingGas(gas); 2], &request(&signed), None).await;
        assert_eq!(status, 422);
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
    }
    body["checkWitness"] = json!(true);
    for other in [Absent, Success] {
        let (status, result) = query(api, mock, [Pending, other], &body, None).await;
        assert_eq!(status, 422, "{other:?}");
        assert_eq!(result["error"], "EVM_NODE_RECEIPT_WITNESS_MISMATCH");
    }
    journal(api, mock).await;
    println!("Base pending {}: signed single and paired observations, metadata, signature, receipt race, restart, inclusion, loss and revert checked",mock.q["kind"]);
}

async fn journal(api: &Api, mock: &Mock<'_>) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pending.ndjson");
    let mut last = String::new();
    for (i, (case, expected, revision, reorg)) in [
        (Pending, "NOT_OBSERVED", 1, 0),
        (Pending, "PENDING", 2, 0),
        (Pending, "PENDING", 2, 0),
        (PendingRace, "ERROR", 2, 0),
        (Absent, "NOT_OBSERVED", 3, 0),
        (Pending, "PENDING", 4, 0),
        (Success, "SUCCESS", 5, 0),
        (Pending, "PENDING", 6, 1),
        (Reverted, "REVERTED", 7, 1),
        (Reverted, "REVERTED", 7, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let mut body = request(mock);
        body["persist"] = json!(true);
        body["checkPending"] = json!(i == 1);
        body["checkWitness"] = json!(i == 1);
        if i > 0 {
            body.as_object_mut().unwrap().remove("binding");
            body["bindingHash"] = mock.build["bindingHash"].clone();
        }
        let (status, result) = query(api, mock, [case; 2], &body, Some(&path)).await;
        let saved = fs::read_to_string(&path).unwrap();
        assert_eq!(
            saved.lines().count(),
            revision,
            "step {i} {}",
            result["error"]
        );
        assert!(!saved.contains(&hex::encode(&mock.wire[mock.wire.len() - 32..])));
        if last.lines().count() == revision {
            assert!(last == saved);
        }
        last = saved;
        if case == PendingRace {
            assert_eq!(status, 422);
            assert_eq!(result["error"], "EVM_NODE_RECEIPT_MISMATCH");
            continue;
        }
        assert_eq!(status, 200, "step {i} {}", result["error"]);
        assert_eq!(result["status"], expected);
        assert_eq!(result["journal"]["revision"], revision);
        assert_eq!(result["journal"]["reorganizations"], reorg);
        assert_eq!(result["journal"]["recovered"], i > 0);
        for field in ["checkPending", "checkBalances", "checkWitness"] {
            assert_eq!(result["journal"][field], i > 0, "{field}");
        }
        assert_eq!(result.get("pending").is_some(), i > 0);
        assert_eq!(result["pending"].is_null(), case != Pending || i == 0);
    }
}
