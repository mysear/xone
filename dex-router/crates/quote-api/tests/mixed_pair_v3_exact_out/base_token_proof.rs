//! Build Base token storage trees independently from the observed ledger.
//! The state root covers the native accounts and these three contracts.
use super::{bytes, list, post_receipt, state_proof::Mode::Tokens, Api, Case, Head, Mock};
use crate::signed_binding::tracked;
use alloy_primitives::{keccak256, B256, U256};
use alloy_rlp::Encodable;
use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};
use std::{fs, path::Path, sync::OnceLock};

const WETH: &str = "0x4200000000000000000000000000000000000006";
pub(crate) const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
pub(crate) const IMPL: &str = "0x2ce6311ddae708829bc0784c967b7d77d19fd779";
pub(crate) const POINTER: &str =
    "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3";

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Mode {
    Valid,
    HighBit,
    Balance,
    Allowance,
    BadBranch,
    ProxyPointer,
    TokenCode,
    ImplCode,
}

pub(crate) fn code(owner: &str) -> B256 {
    static ARCHIVE: OnceLock<Value> = OnceLock::new();
    let archive = ARCHIVE.get_or_init(|| {
        serde_json::from_slice(&fs::read(std::env::var_os("XONE_BASE_PRESTATE").unwrap()).unwrap())
            .unwrap()
    });
    let record = archive["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["address"] == owner)
        .unwrap();
    let digest = keccak256(bytes(&record["code"]));
    assert_eq!(record["proof"]["codeHash"], format!("{digest:#x}"));
    digest
}

pub(crate) fn mapping(owner: &str, key: B256) -> B256 {
    let mut buf = [0u8; 64];
    buf[12..32].copy_from_slice(&hex::decode(&owner[2..]).unwrap());
    buf[32..].copy_from_slice(key.as_slice());
    keccak256(buf)
}

fn storage(entries: Vec<(B256, U256)>) -> (B256, Value) {
    let mut leaves: Vec<_> = entries
        .into_iter()
        .map(|(key, value)| (Nibbles::unpack(keccak256(key)), key, value))
        .collect();
    leaves.sort_by_key(|v| v.0);
    let paths = leaves.iter().map(|v| v.0).collect();
    let mut trie = HashBuilder::default().with_proof_retainer(ProofRetainer::new(paths));
    for (path, _, amount) in &leaves {
        if !amount.is_zero() {
            trie.add_leaf(*path, &alloy_rlp::encode(*amount));
        }
    }
    let root = trie.root();
    let nodes = trie.take_proof_nodes();
    leaves.sort_by_key(|v| v.1);
    let proofs: Vec<_> = leaves
        .into_iter()
        .map(|(path, key, value)| {
            let proof: Vec<_> = nodes
                .matching_nodes_sorted(&path)
                .into_iter()
                .map(|(_, node)| format!("0x{}", hex::encode(node)))
                .collect();
            json!({"key":format!("{key:#x}"),"value":format!("0x{value:x}"),"proof":proof})
        })
        .collect();
    (root, json!(proofs))
}

pub(super) fn attach(
    mock: &Mock<'_>,
    amounts: &Value,
    mode: Mode,
    accounts: &mut Value,
    leaves: &mut Vec<(Nibbles, &str, Vec<u8>)>,
) -> Value {
    let context = &mock.q["executionBinding"];
    let payer = context["caller"].as_str().unwrap();
    let recipient = context["recipient"].as_str().unwrap();
    let executor = mock.build["transaction"]["to"].as_str().unwrap();
    let audit = &amounts["poolAudit"];
    let allowance = &audit["allowance"]["after"];
    let mut result = json!({"tokens":{}, "allowance":{"token":context["sellToken"],"owner":payer,"spender":executor,"after":allowance}});
    let mut add = |owner: &'static str, digest: B256, root: B256, proofs: Value| {
        let mut fields = vec![];
        1u64.encode(&mut fields);
        0u64.encode(&mut fields);
        root.as_slice().encode(&mut fields);
        digest.as_slice().encode(&mut fields);
        leaves.push((
            Nibbles::unpack(keccak256(hex::decode(&owner[2..]).unwrap())),
            owner,
            list(fields),
        ));
        accounts[owner] = json!({"address":owner,"nonce":"0x1","balance":"0x0","storageHash":format!("{root:#x}"),"codeHash":format!("{digest:#x}"),"storageProof":proofs});
    };
    let slot = |index: u64| B256::from(U256::from(index).to_be_bytes::<32>());
    let read = |amount: &Value| U256::from_str_radix(amount.as_str().unwrap(), 10).unwrap();
    for (token, base) in [(WETH, 3), (USDC, 9)] {
        let sell = context["sellToken"] == token;
        let side = if sell { "sell" } else { "buy" };
        let mut balances = json!({(executor):audit["executor"][side]["after"]});
        if sell {
            balances[payer] = amounts["callerSellAfter"].clone();
        } else {
            balances[recipient] = amounts["recipientBuyAfter"].clone();
        }
        for (address, pool) in audit["pools"].as_object().unwrap() {
            balances[address] = pool[side]["after"].clone();
        }
        let mut entries = Vec::new();
        for (owner, amount) in balances.as_object().unwrap() {
            let mut value = read(amount);
            if mode == Mode::Balance && owner == executor && sell {
                value += U256::from(1);
            }
            if mode == Mode::HighBit && token == USDC && owner == executor {
                value |= U256::from(1) << 255;
            }
            entries.push((mapping(owner, slot(base)), value));
        }
        if sell {
            let mut value = read(allowance);
            if mode == Mode::Allowance {
                value += U256::from(1);
            }
            entries.push((mapping(executor, mapping(payer, slot(base + 1))), value));
        }
        let digest = if mode == Mode::TokenCode && token == WETH {
            keccak256([0u8])
        } else {
            code(token)
        };
        let mut summary = json!({"codeHash":format!("{digest:#x}"),"balances":balances});
        if token == USDC {
            let mut word = U256::from_str_radix(&IMPL[2..], 16).unwrap();
            if mode == Mode::ProxyPointer {
                word += U256::from(1);
            }
            entries.push((POINTER.parse().unwrap(), word));
            let implementation = if mode == Mode::ImplCode {
                keccak256([0u8])
            } else {
                code(IMPL)
            };
            add(IMPL, implementation, keccak256([0x80]), json!([]));
            summary["implementation"] =
                json!({"address":IMPL,"codeHash":format!("{implementation:#x}")});
        }
        let (root, mut proofs) = storage(entries);
        if mode == Mode::BadBranch && sell {
            proofs[0]["proof"][0] = json!("0xc0");
        }
        add(token, digest, root, proofs);
        result["tokens"][token] = summary;
    }
    result
}

pub(super) async fn verify(api: &Api, mock: &Mock<'_>, journal: &Path) {
    use Mode::*;
    const BAD: &str = "EVM_NODE_RECEIPT_MISMATCH";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("token-proof");
    fs::copy(journal, &path).unwrap();
    let tx = format!("{:#x}", keccak256(mock.wire));
    let body = json!({"transactionHash":tx,"binding":mock.build["binding"],"checkTokenProof":true});
    for mode in [
        Balance,
        Allowance,
        BadBranch,
        ProxyPointer,
        TokenCode,
        ImplCode,
        HighBit,
    ] {
        let node = mock
            .start_with_proof(Case::Success, Head::Off, true, None, Some(Tokens(mode)))
            .await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &node.url, "");
        let (status, result) = post_receipt(&fresh, &body, Case::Success).await;
        if mode == HighBit {
            assert_eq!(status, 200, "{mode:?} {}", result["error"]);
            assert_eq!(result["tokenProof"], node.expected_tokens);
        } else {
            assert_eq!(status, 422, "{mode:?}");
            assert_eq!(result["error"], BAD, "{mode:?}");
        }
    }
    // Upgrade native evidence without changing the block. A subsequent
    // witness fault must still fail after callers explicitly clear the flag.
    let primary = mock
        .start_with_proof(Case::Success, Head::At, true, None, Some(Tokens(Valid)))
        .await;
    for (mode, enabled, revision) in [
        (Valid, false, 1),
        (Valid, true, 2),
        (BadBranch, false, 0),
        (Valid, false, 2),
    ] {
        let witness = mock
            .start_with_proof(Case::Success, Head::At, true, None, Some(Tokens(mode)))
            .await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &primary.url, &witness.url);
        let before = fs::read(&path).unwrap();
        let page=tracked::page(&fresh,json!({"refresh":true,"checks":{"checkStateProof":revision==1,"checkFinality":revision==1,"checkTokenProof":enabled}})).await;
        let update = &page["items"][0]["refresh"];
        if mode == BadBranch {
            assert_eq!(update["error"], BAD);
        } else {
            assert_eq!(update["status"], "SUCCESS", "{}", update["error"]);
            assert_eq!(update["revision"], revision);
        }
        if !enabled && revision != 1 {
            assert!(fs::read(&path).unwrap() == before);
        }
    }
    let witness = mock
        .start_with_proof(Case::Success, Head::At, true, None, Some(Tokens(Valid)))
        .await;
    let fresh = tracked::reopen(api, &path, mock.genesis, &primary.url, &witness.url);
    let resume =
        json!({"transactionHash":tx,"bindingHash":mock.build["bindingHash"],"persist":true});
    let (status, result) = post_receipt(&fresh, &resume, Case::Success).await;
    assert_eq!(status, 200, "{}", result["error"]);
    assert_eq!(result["tokenProof"], primary.expected_tokens);
    for flag in [
        "checkTokenProof",
        "checkStateProof",
        "checkPoolBalances",
        "checkFinality",
        "checkWitness",
        "checkBalances",
        "recovered",
    ] {
        assert_eq!(result["journal"][flag], true, "{flag}");
    }
    tracked::check_frontend_proofs(&fresh).await;
    println!(
        "Base token proof {}: balance, allowance, storage, proxy, runtime and dual restart checks",
        mock.q["kind"]
    );
}
