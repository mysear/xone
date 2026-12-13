//! Derive independent Coreth storage proofs from post-transaction VM reads.
//! Zero mappings are proven by absence. The implementation lives in its own
//! account, while all balance slots live under the proxy's storage root.
use super::super::super::rpc::{SLOT, USDT_IMPL, USDT_SLOT};
use super::super::{bytes, Archive, Scenario, BTC, USDC, USDT, WAVAX};
use alloy_primitives::{keccak256, B256, U256};
use alloy_trie::{proof::ProofRetainer, HashBuilder, Nibbles};
use serde_json::{json, Value};

pub(super) struct Contract<'a> {
    pub owner: &'a str,
    pub code: B256,
    pub root: B256,
    pub proofs: Value,
}

fn storage(entries: Vec<(B256, U256)>) -> (B256, Value) {
    let mut leaves: Vec<_> = entries
        .into_iter()
        .map(|(mut key, value)| {
            key[0] &= 0xfe;
            (Nibbles::unpack(keccak256(key)), key, value)
        })
        .collect();
    leaves.sort_by_key(|l| l.0);
    let paths = leaves.iter().map(|l| l.0).collect();
    let mut trie = HashBuilder::default().with_proof_retainer(ProofRetainer::new(paths));
    for (path, _, value) in &leaves {
        if !value.is_zero() {
            trie.add_leaf(*path, &alloy_rlp::encode(*value));
        }
    }
    let root = trie.root();
    let nodes = trie.take_proof_nodes();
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

fn allowance_slot(allowance: &Value) -> B256 {
    let index = match allowance["token"].as_str().unwrap() {
        BTC => 1,
        WAVAX => 4,
        USDC => 10,
        USDT => 52,
        _ => panic!("unknown allowance token"),
    };
    let mut mapping = [0u8; 64];
    mapping[12..32]
        .copy_from_slice(&hex::decode(&allowance["owner"].as_str().unwrap()[2..]).unwrap());
    mapping[63] = index;
    // Partition only the final nested slot. The intermediate hash remains intact.
    let inner = keccak256(mapping);
    mapping[32..].copy_from_slice(inner.as_slice());
    mapping[12..32]
        .copy_from_slice(&hex::decode(&allowance["spender"].as_str().unwrap()[2..]).unwrap());
    keccak256(mapping)
}

pub(super) fn contracts<'a>(
    archive: &'a Archive,
    tokens: &'a Value,
    allowance: &Value,
    s: Scenario,
) -> Vec<Contract<'a>> {
    let mut result = Vec::new();
    for (token, owners) in tokens.as_object().unwrap() {
        let (slot, proxy) = match token.as_str() {
            USDC => (9, Some((SLOT, archive.implementation.as_str()))),
            USDT => (51, Some((USDT_SLOT, USDT_IMPL))),
            BTC => (0, None),
            WAVAX => (3, None),
            _ => panic!("unknown token {token}"),
        };
        let mut entries = Vec::new();
        for (owner, point) in owners.as_object().unwrap() {
            let mut mapping = [0u8; 64];
            mapping[12..32].copy_from_slice(&hex::decode(&owner[2..]).unwrap());
            mapping[63] = slot;
            let mut value = U256::from_str_radix(point["after"].as_str().unwrap(), 10).unwrap();
            if s == Scenario::WrongTokenLeaf && token == USDC && entries.is_empty() {
                value += U256::from(1);
            }
            if s == Scenario::UsdcHighBit && token == USDC {
                assert!(!value.bit(255));
                value |= U256::from(1) << 255;
            }
            entries.push((keccak256(mapping), value));
        }
        if allowance["token"] == token.as_str() {
            let mut value = U256::from_str_radix(allowance["after"].as_str().unwrap(), 10).unwrap();
            if s == Scenario::WrongAllowanceLeaf {
                value += U256::from(1);
            }
            entries.push((allowance_slot(allowance), value));
        }
        if let Some((key, implementation)) = proxy {
            let mut pointer = U256::from_str_radix(&implementation[2..], 16).unwrap();
            if s == Scenario::WrongProxyPointer && token == USDC {
                pointer |= U256::from(1) << 160;
            }
            entries.push((key.parse().unwrap(), pointer));
            let code = if s == Scenario::WrongImplementationCode && token == USDC {
                keccak256([0u8])
            } else {
                keccak256(bytes(&archive.code[implementation]))
            };
            result.push(Contract {
                owner: implementation,
                code,
                root: keccak256([0x80u8]),
                proofs: json!([]),
            });
        }
        let (root, proofs) = storage(entries);
        let code = if s == Scenario::WrongTokenCode && proxy.is_none() {
            keccak256([0u8])
        } else {
            keccak256(bytes(&archive.code[token]))
        };
        result.push(Contract {
            owner: token,
            code,
            root,
            proofs,
        });
    }
    result
}

pub(super) fn select(account: &mut Value, args: &Value, s: Scenario, allowance: &Value) {
    use Scenario::*;
    let proofs = account["storageProof"].as_array_mut().unwrap();
    let keys = args[1].as_array().unwrap();
    // Proof upgrades query the very same block, adding only the allowance key.
    if args[0] == allowance["token"] {
        let mut key = allowance_slot(allowance);
        key[0] &= 0xfe;
        let slot = json!(format!("{key:#x}"));
        if !keys.contains(&slot) {
            proofs.retain(|entry| entry["key"] != slot);
        }
    }
    assert_eq!(keys.len(), proofs.len());
    assert!(proofs.iter().all(|p| keys.contains(&p["key"])));
    if args[0] != USDC {
        return;
    }
    // Return a different order and corrupt only the selected RPC evidence.
    proofs.sort_by_key(|p| keys.iter().position(|k| *k == p["key"]).unwrap());
    proofs.reverse();
    match s {
        AlteredStorageNode => proofs[0]["proof"][0] = json!("0xc0"),
        AlteredStorageValue => {
            proofs[0]["value"] = json!("0xffffffffffffffffffffffffffffffffffffffffffffff")
        }
        DuplicateStorageSlot => proofs[0] = proofs[1].clone(),
        MissingStorageSlot => {
            proofs.pop();
        }
        WrongStorageKey => proofs[0]["key"] = json!(format!("0x{}", "ff".repeat(32))),
        _ => {}
    }
}
