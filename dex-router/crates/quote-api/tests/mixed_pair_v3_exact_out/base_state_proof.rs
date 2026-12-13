//! Construct a controlled post-state trie from the Jovian native ledger.
use super::{bytes, commit_header, list, post_receipt, sign_base_fixture, Api, Case, Head, Mock};
use crate::signed_binding::tracked;
use alloy_primitives::keccak256;
use alloy_rlp::Encodable;
use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};
use std::{fs, path::Path};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Valid,
    DamagedBranch,
    VaultBalance,
    PayerBalance,
    PayerNonce,
    ExecutorCode,
    Tokens(super::token_proof::Mode),
}

pub(super) fn attach(
    mock: &Mock<'_>,
    block: &mut Value,
    receipts: &mut Value,
    amounts: &Value,
    mode: Mode,
) -> (Value, Value, Value) {
    let payer = mock.q["executionBinding"]["caller"].as_str().unwrap();
    let executor = mock.build["transaction"]["to"].as_str().unwrap();
    let storage = keccak256([0x80]);
    let code = keccak256(bytes(mock.runtime));
    let mut leaves = Vec::new();
    let mut accounts = json!({});
    let mut native = json!({});
    let mut owners = amounts["nativeAccounts"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect::<Vec<_>>();
    if !owners.contains(&executor) {
        owners.push(executor);
    }
    for owner in owners {
        let after = &amounts["nativeAccounts"][owner]["after"];
        let mut balance = 0u64;
        if !after.is_null() {
            native[owner] = after.clone();
            balance = after.as_str().unwrap().parse().unwrap();
        }
        // Commit internally valid but inconsistent leaves. A trie-only check
        // would accept them without comparing against the transaction ledger.
        if (mode == Mode::VaultBalance && owner == "0x420000000000000000000000000000000000001a")
            || (mode == Mode::PayerBalance && owner == payer)
        {
            balance += 1;
        }
        let nonce = if owner == payer {
            10u64 + u64::from(mode == Mode::PayerNonce)
        } else {
            1
        };
        let digest = if owner == executor && mode != Mode::ExecutorCode {
            code
        } else {
            keccak256([])
        };
        let mut fields = Vec::new();
        nonce.encode(&mut fields);
        balance.encode(&mut fields);
        storage.as_slice().encode(&mut fields);
        digest.as_slice().encode(&mut fields);
        let path = Nibbles::unpack(&keccak256(hex::decode(&owner[2..]).unwrap()));
        leaves.push((path, owner, list(fields)));
        accounts[owner] = json!({"address":owner,"nonce":format!("0x{nonce:x}"),"balance":format!("0x{balance:x}"),
            "storageHash":format!("{storage:#x}"),"codeHash":format!("{digest:#x}"),"storageProof":[]});
    }
    let mut tokens = Value::Null;
    if let Mode::Tokens(scenario) = mode {
        tokens = super::token_proof::attach(mock, amounts, scenario, &mut accounts, &mut leaves);
    }
    leaves.sort_by_key(|(path, _, _)| *path);
    let paths: Vec<_> = leaves.iter().map(|(path, _, _)| *path).collect();
    let mut trie = HashBuilder::default().with_proof_retainer(ProofRetainer::new(paths));
    for (path, _, leaf) in &leaves {
        trie.add_leaf(*path, leaf);
    }
    block["stateRoot"] = json!(format!("{:#x}", trie.root()));
    let nodes = trie.take_proof_nodes();
    for (path, owner, _) in leaves {
        let proof: Vec<_> = nodes
            .matching_nodes_sorted(&path)
            .into_iter()
            .map(|(_, node)| format!("0x{}", hex::encode(node)))
            .collect();
        accounts[owner]["accountProof"] = json!(proof);
    }
    if mode == Mode::DamagedBranch {
        accounts[payer]["accountProof"][0] = json!("0xc0");
    }
    commit_header(block);
    if !tokens.is_null() {
        tokens["blockHash"] = block["hash"].clone();
        tokens["stateRoot"] = block["stateRoot"].clone();
    }
    for receipt in receipts.as_array_mut().unwrap() {
        receipt["blockHash"] = block["hash"].clone();
        for log in receipt["logs"].as_array_mut().unwrap() {
            log["blockHash"] = block["hash"].clone();
        }
    }
    (
        accounts,
        json!({"blockHash":block["hash"],"stateRoot":block["stateRoot"],
        "payer":payer,"executor":executor,"executorCodeHash":format!("{code:#x}"),
        "nonceAfter":amounts["nonceAfter"],"nativeAccounts":native}),
        tokens,
    )
}

pub(super) async fn verify(api: &Api, mock: &Mock<'_>, journal: &Path, key: &secp256k1::SecretKey) {
    use Case::*;
    use Mode::*;
    const BAD: &str = "EVM_NODE_RECEIPT_MISMATCH";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proof");
    fs::copy(journal, &path).unwrap();
    let hash = format!("{:#x}", keccak256(mock.wire));
    let body =
        json!({"transactionHash":hash,"binding":mock.build["binding"],"checkStateProof":true});
    for (case, mode) in [
        (Absent, Valid),
        (Interior, Valid),
        (Success, DamagedBranch),
        (Success, VaultBalance),
        (Success, PayerBalance),
        (Success, PayerNonce),
        (Success, ExecutorCode),
        (Reverted, Valid),
        (PayerIsMiner, Valid),
    ] {
        let tail = (case == Interior).then(|| sign_base_fixture(key, mock.build, 10, 600_000));
        let node = mock
            .start_with_proof(case, Head::Off, true, tail, Some(mode))
            .await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &node.url, "");
        let (status, result) = post_receipt(&fresh, &body, case).await;
        if matches!(case, Reverted | PayerIsMiner) {
            assert_eq!(status, 200, "{case:?} {}", result["error"]);
            assert_eq!(result["stateProof"], node.expected_proof);
            assert!(result["settlement"]["balances"].is_object());
        } else {
            assert_eq!(status, 422, "{case:?} {mode:?}");
            assert_eq!(result["error"], BAD, "{case:?} {mode:?}");
        }
    }
    // Both sources report the same header. Only the witness returns a
    // broken proof after the first restart. The failed refresh must not write.
    let primary = mock
        .start_with_proof(Success, Head::At, true, None, Some(Valid))
        .await;
    for (mode, enable) in [(Valid, true), (DamagedBranch, false), (Valid, false)] {
        let witness = mock
            .start_with_proof(Success, Head::At, true, None, Some(mode))
            .await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &primary.url, &witness.url);
        let before = fs::read(&path).unwrap();
        let page = tracked::page(
            &fresh,
            json!({"refresh":true,"checks":{"checkStateProof":enable,
            "checkFinality":enable,"checkPoolBalances":enable}}),
        )
        .await;
        let update = &page["items"][0]["refresh"];
        if mode == Valid {
            assert_eq!(update["status"], "SUCCESS", "{}", update["error"]);
            assert_eq!(update["revision"], 1);
        } else {
            assert_eq!(update["error"], BAD);
        }
        if !enable {
            assert!(fs::read(&path).unwrap() == before);
        }
        assert!(witness
            .calls
            .lock()
            .unwrap()
            .iter()
            .any(|method| method == "eth_getProof"));
    }
    let witness = mock
        .start_with_proof(Success, Head::At, true, None, Some(Valid))
        .await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &primary.url, &witness.url);
    let resume =
        json!({"transactionHash":hash,"bindingHash":mock.build["bindingHash"],"persist":true});
    let (status, result) = post_receipt(&fresh, &resume, Success).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["stateProof"], primary.expected_proof);
    for flag in [
        "checkStateProof",
        "checkPoolBalances",
        "checkFinality",
        "checkWitness",
        "checkBalances",
        "recovered",
    ] {
        assert_eq!(result["journal"][flag], true, "{flag}");
    }
    println!("Base state proof {}: native accounts, payer nonce, executor code, dual recovery and invalid leaves checked",mock.q["kind"]);
}
