//! Independently validate the actual Shanghai trees, before constructing
//! the separate Jovian block used to exercise the receipt API.
use super::{amount, quantity, WETH};
use crate::base_receipt::token_proof::{code, mapping, IMPL, POINTER, USDC};
use alloy_primitives::{keccak256, Bytes, B256, U256};
use alloy_rlp::{Encodable, Header};
use alloy_trie::{proof::verify_proof, Nibbles, TrieAccount};
use serde_json::Value;
use std::collections::BTreeMap;
#[path = "../common/receipt_wire.rs"]
mod wire;
use wire::{bytes, list, receipt_wire, root};

fn hash(v: &Value) -> B256 {
    v.as_str().unwrap().parse().unwrap()
}

fn number(v: &Value) -> U256 {
    U256::from_str_radix(v.as_str().unwrap().strip_prefix("0x").unwrap(), 16).unwrap()
}

fn header(block: &Value) {
    let mut fields = Vec::new();
    for key in [
        "parentHash",
        "sha3Uncles",
        "miner",
        "stateRoot",
        "transactionsRoot",
        "receiptsRoot",
        "logsBloom",
        "difficulty",
        "number",
        "gasLimit",
        "gasUsed",
        "timestamp",
        "extraData",
        "mixHash",
        "nonce",
        "baseFeePerGas",
        "withdrawalsRoot",
    ] {
        match key {
            "difficulty" | "number" | "gasLimit" | "gasUsed" | "timestamp" | "baseFeePerGas" => {
                number(&block[key]).encode(&mut fields)
            }
            _ => bytes(&block[key]).as_slice().encode(&mut fields),
        }
    }
    assert_eq!(keccak256(list(fields)), hash(&block["hash"]));
}

fn nodes(proof: &Value) -> Vec<Bytes> {
    proof
        .as_array()
        .unwrap()
        .iter()
        .map(|v| bytes(v).into())
        .collect()
}

fn account(
    state: B256,
    owner: &str,
    proof: &Value,
    code_hash: B256,
    mut expected: BTreeMap<B256, U256>,
) {
    assert_eq!(proof["address"], owner);
    let leaf = TrieAccount {
        nonce: quantity(&proof["nonce"]),
        balance: number(&proof["balance"]),
        storage_root: hash(&proof["storageHash"]),
        code_hash,
    };
    assert_eq!(leaf.code_hash, hash(&proof["codeHash"]));
    let path = nodes(&proof["accountProof"]);
    let key = keccak256(bytes(&proof["address"]));
    let committed = |candidate: &TrieAccount| {
        verify_proof(
            state,
            Nibbles::unpack(key),
            Some(alloy_rlp::encode(candidate)),
            &path,
        )
        .is_ok()
    };
    assert!(committed(&leaf));
    // Replay this exact branch with a forged leaf. A valid account proof
    // must bind both the debit and the storage commitment to this header.
    assert!(!committed(&TrieAccount {
        balance: leaf.balance ^ U256::from(1),
        ..leaf
    }));
    assert!(!committed(&TrieAccount {
        storage_root: !leaf.storage_root,
        ..leaf
    }));
    for item in proof["storageProof"].as_array().unwrap() {
        // Ganache can return a quantity instead of a padded storage key.
        let key = B256::from(number(&item["key"]).to_be_bytes::<32>());
        let value = expected
            .remove(&key)
            .expect("unexpected or duplicate token slot");
        assert_eq!(number(&item["value"]), value);
        // A cleared allowance or zero balance needs a valid exclusion path.
        verify_proof(
            leaf.storage_root,
            Nibbles::unpack(keccak256(key)),
            (!value.is_zero()).then(|| alloy_rlp::encode(value)),
            &nodes(&item["proof"]),
        )
        .unwrap();
    }
    assert!(expected.is_empty());
}

fn balances(q: &Value, binding: &Value, point: &Value, state: B256, executor_code: B256) {
    let ctx = &q["executionBinding"];
    let payer = binding["transaction"]["from"].as_str().unwrap();
    let executor = binding["transaction"]["to"].as_str().unwrap();
    let recipient = ctx["recipient"].as_str().unwrap();
    assert_eq!(ctx["caller"], payer);
    let eoa = &point["payerProof"];
    account(state, payer, eoa, keccak256([]), BTreeMap::new());
    assert_eq!(amount(&point["native"]), number(&eoa["balance"]));
    assert_eq!(amount(&point["nonce"]), number(&eoa["nonce"]));
    account(
        state,
        executor,
        &point["executorProof"],
        executor_code,
        BTreeMap::new(),
    );
    let pools = binding["pool_state_hashes"].as_object().unwrap();
    assert_eq!(point["poolProofs"].as_object().unwrap().len(), pools.len());
    for pool in pools.keys() {
        account(
            state,
            pool,
            &point["poolProofs"][pool],
            code(pool),
            BTreeMap::new(),
        );
    }
    let proofs = &point["proofs"];
    assert_eq!(proofs.as_object().unwrap().len(), 3);
    account(state, IMPL, &proofs[IMPL], code(IMPL), BTreeMap::new());
    for (token, base) in [(WETH, 3u64), (USDC, 9)] {
        let sell = ctx["sellToken"] == token;
        let side = if sell { "sell" } else { "buy" };
        let slot = |n| B256::from(U256::from(n).to_be_bytes::<32>());
        let balance = |owner: &str| mapping(owner, slot(base));
        let mut expected = BTreeMap::new();
        if sell {
            expected.insert(balance(payer), amount(&point["payerSell"]));
            expected.insert(
                mapping(executor, mapping(payer, slot(base + 1))),
                amount(&point["allowance"]),
            );
        } else {
            assert_eq!(ctx["buyToken"], token);
            expected.insert(balance(recipient), amount(&point["recipientBuy"]));
        }
        expected.insert(balance(executor), amount(&point["executor"][side]));
        for route in q["routes"].as_array().unwrap() {
            let path = if binding["exact_out"] == true {
                route
            } else {
                &route["path"]
            };
            let pool = path["edges"][0]["pool_id"].as_str().unwrap();
            expected.insert(balance(pool), amount(&point["pools"][pool][side]));
        }
        if token == USDC {
            expected.insert(
                POINTER.parse().unwrap(),
                U256::from_str_radix(&IMPL[2..], 16).unwrap(),
            );
        }
        account(state, token, &proofs[token], code(token), expected);
    }
}

// Ganache 7.9.2 commits a failed receipt's status as the single byte 0x00.
// Keep this local to its Shanghai trie. The Jovian fixture and production
// verifier must still encode integer zero as the empty string (0x80).
fn ganache_receipt(receipt: &mut Value) -> Vec<u8> {
    let mut wire = receipt_wire(receipt);
    if quantity(&receipt["status"]) == 0 {
        assert_eq!(wire[0], 2);
        let mut payload = &wire[1..];
        let header = Header::decode(&mut payload).unwrap();
        assert!(header.list);
        assert_eq!(header.payload_length, payload.len());
        assert_eq!(payload[0], 0x80);
        let status = wire.len() - payload.len();
        wire[status] = 0;
    }
    wire
}

pub(super) fn verify(q: &Value, binding: &Value, signed: &Value, row: &Value, executor_code: B256) {
    let parent = &row["parentHeader"];
    let block = &row["block"];
    header(parent);
    header(block);
    assert_eq!(parent["hash"], block["parentHash"]);
    assert_eq!(quantity(&parent["number"]) + 1, quantity(&block["number"]));
    let wire = bytes(&signed["signedTransaction"]);
    assert_eq!(keccak256(&wire), hash(&row["receipt"]["transactionHash"]));
    assert_eq!(block["transactionsRoot"], root(&[wire]));
    let mut receipt = row["receipt"].clone();
    assert_eq!(quantity(&receipt["transactionIndex"]), 0);
    assert_eq!(receipt["cumulativeGasUsed"], block["gasUsed"]);
    assert_eq!(
        block["receiptsRoot"],
        root(&[ganache_receipt(&mut receipt)])
    );
    assert_eq!(receipt["logsBloom"], block["logsBloom"]);
    assert_eq!(receipt["logsBloom"], row["receipt"]["logsBloom"]);
    let (before, after) = (&row["before"], &row["after"]);
    balances(
        q,
        binding,
        before,
        hash(&parent["stateRoot"]),
        executor_code,
    );
    balances(q, binding, after, hash(&block["stateRoot"]), executor_code);
    assert_eq!(before["executor"], after["executor"]);
    for field in ["storageHash", "nonce", "balance"] {
        assert_eq!(
            before["executorProof"][field],
            after["executorProof"][field]
        );
    }
    let success = quantity(&receipt["status"]) == 1;
    for pool in binding["pool_state_hashes"].as_object().unwrap().keys() {
        let left = &before["poolProofs"][pool];
        let right = &after["poolProofs"][pool];
        assert_eq!(left["nonce"], right["nonce"]);
        assert_eq!(left["balance"], right["balance"]);
        assert_eq!(left["storageHash"] != right["storageHash"], success);
    }
    if !success {
        for token in [WETH, USDC] {
            assert_eq!(
                before["proofs"][token]["storageHash"],
                after["proofs"][token]["storageHash"]
            );
        }
    }
    println!("Base Shanghai headers, signed transaction, receipt, payer, executor, pool and token proofs checked");
}
