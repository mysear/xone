//! Paired RPC observations, including independent failures and journal upgrades.
use super::{
    base_deposit, bytes, commit_header, deposit_wire, post_receipt, receipt_wire, root, Api, Case,
    Mock,
};
use alloy_primitives::keccak256;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum Head {
    Off,
    Down,
    Behind,
    At,
    Ahead,
    Further,
    Divergent,
    Fork,
    Invalid,
    WrongParent,
    BrokenLink,
    WrongPredecessor,
    Advancing,
    Regressing,
    Far,
    CanonicalFork,
    WrongInterval,
}

// Adjacent blocks only have an L1 attributes deposit. Use a previous L1
// origin for the parent, then increment the sequence within the target epoch.
fn deposit_only(tag: &mut Value, offset: i64) {
    let mut tx = base_deposit(&Value::Null, tag["number"].as_str().unwrap());
    let mut input = bytes(&tx["input"]);
    if offset < 0 {
        input[20..36].fill(0);
        input[100..132].fill(0x10);
    } else {
        input[12..20].copy_from_slice(&offset.to_be_bytes());
    }
    let mut origin = [0; 64];
    origin[..32].copy_from_slice(&input[100..132]);
    origin[56..].copy_from_slice(&input[12..20]);
    let mut domain = [0; 64];
    domain[31] = 1;
    domain[32..].copy_from_slice(keccak256(origin).as_slice());
    tx["sourceHash"] = json!(format!("{:#x}", keccak256(domain)));
    tx["input"] = json!(format!("0x{}", hex::encode(input)));
    let wire = deposit_wire(&tx);
    let mut receipt = json!({"type":"0x7e","status":"0x1","depositNonce":format!("0x{:x}",7+offset),
        "depositReceiptVersion":"0x1","cumulativeGasUsed":"0xc350","logs":[]});
    tag["transactions"] = json!([format!("{:#x}", keccak256(&wire))]);
    tag["transactionsRoot"] = json!(root(&[wire]));
    tag["receiptsRoot"] = json!(root(&[receipt_wire(&mut receipt)]));
    tag["logsBloom"] = receipt["logsBloom"].clone();
    tag["gasUsed"] = receipt["cumulativeGasUsed"].clone();
    tag["blobGasUsed"] = json!("0x0");
    tag["stateRoot"] = json!(format!("{:#x}", keccak256(bytes(&tag["transactionsRoot"]))));
}

impl Head {
    pub(super) fn observed_tag(self, block: &Value, read: usize) -> Value {
        match (self, read) {
            (Self::Advancing, 1..) => Self::Ahead.tag(block),
            (Self::Regressing, 1..) => Self::Behind.tag(block),
            _ => self.tag(block),
        }
    }

    pub(super) fn tag(self, block: &Value) -> Value {
        use Head::*;
        let mut tag = block.clone();
        let number =
            |field: &str| u64::from_str_radix(&block[field].as_str().unwrap()[2..], 16).unwrap();
        let offset = match self {
            Behind | WrongPredecessor => -1,
            At | Fork | Invalid | Advancing | Regressing => 0,
            Ahead | WrongParent | CanonicalFork | WrongInterval => 1,
            Further | Divergent | BrokenLink => 2,
            Far => 65,
            Off | Down => panic!("unexpected tag"),
        };
        tag["number"] = json!(format!(
            "0x{:x}",
            number("number").checked_add_signed(offset).unwrap()
        ));
        tag["timestamp"] = json!(format!(
            "0x{:x}",
            number("timestamp").checked_add_signed(2 * offset).unwrap()
        ));
        if offset != 0 {
            deposit_only(&mut tag, offset);
        }
        if offset < 0 {
            tag["parentHash"] = json!(format!("0x{}", "33".repeat(32)));
            tag["miner"] = json!(super::address(4));
        } else if matches!(self, WrongParent | BrokenLink) {
            tag["parentHash"] = json!(format!("0x{}", "f4".repeat(32)));
        } else if offset > 0 {
            tag["parentHash"] = if offset == 1 {
                block["hash"].clone()
            } else {
                self.intermediate(block)["hash"].clone()
            };
        }
        if matches!(self, Fork | WrongPredecessor) {
            tag["stateRoot"] = json!(format!("0x{}", "f1".repeat(32)));
        }
        if self == WrongInterval {
            tag["timestamp"] = json!(format!("0x{:x}", number("timestamp") + 3));
        }
        commit_header(&mut tag);
        if self == Invalid {
            tag["hash"] = json!(format!("0x{}", "f2".repeat(32)));
        }
        tag
    }

    fn intermediate(self, block: &Value) -> Value {
        let mut earlier = Self::Ahead.tag(block);
        if matches!(self, Self::Divergent | Self::CanonicalFork) {
            earlier["stateRoot"] = json!(format!("0x{}", "f3".repeat(32)));
            commit_header(&mut earlier);
        }
        earlier
    }

    pub(super) fn canonical(self, block: &Value, params: &Value) -> Value {
        let point = if params[0] == Self::Behind.tag(block)["number"] {
            if self == Self::Divergent {
                Self::WrongPredecessor.tag(block)
            } else {
                Self::Behind.tag(block)
            }
        } else if self != Self::WrongInterval && params[0] == Self::Ahead.tag(block)["number"] {
            self.intermediate(block)
        } else {
            self.tag(block)
        };
        assert_eq!(params, &json!([point["number"], false]));
        point
    }
}

pub(super) async fn strict(api: &Api, mock: &Mock<'_>, journal: &std::path::Path) {
    use crate::signed_binding::tracked;
    use Case::*;
    use Head::*;
    const DISAGREE: &str = "EVM_NODE_RECEIPT_WITNESS_MISMATCH";
    const LIMIT: &str = "EVM_NODE_RECEIPT_BODY_LIMIT";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("strict");
    std::fs::copy(journal, &path).unwrap();
    let tx = format!("{:#x}", keccak256(mock.wire));
    let strict = json!({"transactionHash":tx,"binding":mock.build["binding"],"checkFinality":true});
    // Matching tags can hide a disconnected intermediate header or a
    // canonical header which differs from the initial finalized response.
    for (case, h, k, expected) in [
        (Absent, At, At, DISAGREE),
        (Success, Behind, At, DISAGREE),
        (Success, BrokenLink, BrokenLink, DISAGREE),
        (Success, CanonicalFork, CanonicalFork, DISAGREE),
        // Both nodes also return the rehashed three-second child by height.
        (Success, WrongInterval, WrongInterval, DISAGREE),
        (Success, Regressing, At, DISAGREE),
        (Success, Far, Far, LIMIT),
        (Reverted, Advancing, Advancing, ""),
    ] {
        let a = mock.start(case, h, true, None).await;
        let b = mock.start(case, k, true, None).await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &a.url, &b.url);
        let before = std::fs::read(&path).unwrap();
        let (status, result) = post_receipt(&fresh, &strict, case).await;
        assert!(std::fs::read(&path).unwrap() == before);
        if !expected.is_empty() {
            assert_eq!(status, 422, "{case:?} {h:?} {k:?}");
            assert_eq!(result["error"], expected, "{case:?} {h:?} {k:?}");
            continue;
        }
        assert_eq!(status, 200, "{}", result["error"]);
        assert_eq!(result["status"], "REVERTED");
        assert_eq!(result["finality"]["blockHash"], a.expected_block);
        assert_eq!(result["witness"]["matched"], true);
        assert!(result["settlement"]["balances"].is_object());
        assert_eq!(result["finalized"], false);
        assert_eq!(result["verified"], false);
    }

    // Enable strict checks from registration, then omit or explicitly
    // disable them on every restart. An unsuccessful refresh must not write.
    let (block, ..) = super::mined(mock.q, mock.build, mock.wire, Success, None, None);
    let resume =
        json!({"transactionHash":tx,"bindingHash":mock.build["bindingHash"],"persist":true});
    for (h, k, checks, revision) in [
        (At, At, Some(true), 1),
        (BrokenLink, BrokenLink, Some(false), 0),
        (Further, Ahead, None, 2),
        // A valid two-block path on both nodes must include the saved child.
        (Divergent, Divergent, None, 0),
        (At, At, None, 0),
        (Further, Further, None, 3),
    ] {
        let a = mock.start(Success, h, true, None).await;
        let b = mock.start(Success, k, true, None).await;
        let fresh = tracked::reopen(api, &path, mock.genesis, &a.url, &b.url);
        let before = std::fs::read(&path).unwrap();
        let mut body = json!({"refresh":true});
        if let Some(enabled) = checks {
            body["checks"] = json!({"checkFinality":enabled});
        }
        let page = tracked::page(&fresh, body).await;
        let update = &page["items"][0]["refresh"];
        if revision == 0 {
            assert_eq!(update["error"], DISAGREE, "{h:?} {k:?}");
            assert!(std::fs::read(&path).unwrap() == before);
            continue;
        }
        assert_eq!(
            update["status"], "SUCCESS",
            "{h:?} {k:?} {}",
            update["error"]
        );
        assert_eq!(update["revision"], revision);
        drop(fresh);
        let fresh = tracked::reopen(api, &path, mock.genesis, &a.url, &b.url);
        let before = std::fs::read(&path).unwrap();
        let (status, result) = post_receipt(&fresh, &resume, Success).await;
        assert_eq!(status, 200, "{}", result["error"]);
        let common = k.tag(&block);
        assert_eq!(
            result["finality"],
            json!({
                "blockNumber":common["number"], "blockHash":common["hash"],
                "finalizedTagCoversReceipt":true
            })
        );
        for flag in [
            "checkWitness",
            "checkBalances",
            "checkFinality",
            "checkPending",
            "recovered",
        ] {
            assert_eq!(result["journal"][flag], true, "{flag}");
        }
        assert_eq!(result["journal"]["revision"], revision);
        assert!(std::fs::read(&path).unwrap() == before);
    }
    println!("Base strict {}: paired ancestry, canonical rechecks, tracked promotion and restart checked", mock.q["kind"]);
}

#[derive(Debug, Copy, Clone)]
enum Mode {
    OneShot,
    Single,
    Upgrade,
    Resume,
    Unconfigured,
    SameEndpoint,
}

pub(super) async fn verify(api: &Api, mock: Mock<'_>) {
    use Case::*;
    use Head::*;
    use Mode::*;
    const OK: (u16, &str) = (200, "");
    const CONFIG: (u16, &str) = (503, "BASE_RECEIPT_WITNESS_CONFIG");
    const MISMATCH: (u16, &str) = (422, "EVM_NODE_RECEIPT_MISMATCH");
    const DISAGREE: (u16, &str) = (422, "EVM_NODE_RECEIPT_WITNESS_MISMATCH");
    const CONFLICT: (u16, &str) = (409, "RECEIPT_JOURNAL_CONFLICT");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("observations.ndjson");
    let scenarios = [
        (OneShot, Absent, Absent, At, At, OK, 0),
        (OneShot, Reverted, Reverted, At, Ahead, OK, 0),
        (Single, Success, Success, Off, Off, OK, 1),
        (Upgrade, Success, Success, Behind, At, OK, 2),
        (Unconfigured, Success, Success, At, At, CONFIG, 2),
        (SameEndpoint, Success, Success, At, At, CONFIG, 2),
        (
            Resume,
            Success,
            Success,
            At,
            Down,
            (422, "TRANSACTION_RPC_UNAVAILABLE"),
            2,
        ),
        (Resume, Success, Absent, At, At, DISAGREE, 2),
        (Resume, Absent, Success, At, At, DISAGREE, 2),
        (Resume, Success, WrongFee, At, At, MISMATCH, 2),
        (Resume, Success, WrongVault, At, At, MISMATCH, 2),
        (Resume, Success, DifferentBalance, At, At, DISAGREE, 2),
        (Resume, Success, DifferentExecutor, At, At, DISAGREE, 2),
        (Resume, Success, WrongAllowance, At, At, MISMATCH, 2),
        (Resume, Success, Reverted, Behind, Behind, DISAGREE, 2),
        (Resume, Success, Success, At, Invalid, DISAGREE, 2),
        (Resume, Success, Success, At, Fork, DISAGREE, 2),
        (Resume, Success, Success, Fork, Fork, DISAGREE, 2),
        (Resume, Success, Success, Behind, Divergent, DISAGREE, 2),
        (
            Resume,
            Success,
            Success,
            WrongPredecessor,
            WrongPredecessor,
            DISAGREE,
            2,
        ),
        (
            Resume,
            Success,
            Success,
            WrongParent,
            WrongParent,
            DISAGREE,
            2,
        ),
        (Resume, Success, Success, Ahead, BrokenLink, DISAGREE, 2),
        (Resume, Success, Success, Further, Ahead, OK, 3),
        // A new checkpoint alone must not append a record. Conversely an
        // observation that has reached both tags must not silently regress.
        (Resume, Success, Success, At, At, OK, 3),
        (Resume, Success, Success, Behind, Behind, CONFLICT, 3),
        (Resume, Absent, Absent, At, At, CONFLICT, 3),
        (Resume, Reverted, Reverted, At, At, CONFLICT, 3),
        (Resume, Success, Success, Ahead, Further, OK, 3),
    ];
    for (mode, a, b, h, k, expected, revision) in scenarios {
        let pair = (mode, a, b, h, k);
        let primary = mock.start(a, h, true, None).await;
        let secondary = mock.start(b, k, true, None).await;
        let mut config = (*api.config).clone();
        let persistent = !matches!(mode, OneShot);
        if persistent {
            config.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
        }
        let mut fresh = Api::new(config).unwrap();
        let config = &mut Arc::make_mut(&mut fresh.config).config;
        config.chains[0].rpc_urls = vec![primary.url.clone()];
        config.chains[0].genesis_hash = mock.genesis.into();
        config.api.base_receipt_witness_rpc = match mode {
            Unconfigured => String::new(),
            SameEndpoint => primary.url.clone(),
            _ => secondary.url.clone(),
        };
        let mut body =
            json!({"transactionHash":format!("{:#x}",keccak256(mock.wire)),"persist":persistent});
        if matches!(mode, Single | OneShot) {
            body["binding"] = mock.build["binding"].clone();
        } else {
            body["bindingHash"] = mock.build["bindingHash"].clone();
        }
        if matches!(mode, OneShot | Upgrade) {
            body["checkWitness"] = json!(true);
        }
        if matches!(mode, Upgrade) {
            body["checkPoolBalances"] = json!(true);
        }
        let previous = std::fs::read(&path).unwrap_or_default();
        let (status, result) = post_receipt(&fresh, &body, a).await;
        assert_eq!(status, expected.0, "{pair:?} {}", result["error"]);
        assert_eq!(
            fresh.config.config.chains[0].rpc_urls,
            [primary.url.clone()]
        );
        let log = std::fs::read_to_string(&path).unwrap_or_default();
        assert_eq!(log.lines().count(), revision, "{pair:?}");
        for text in [
            primary.url.as_str(),
            secondary.url.as_str(),
            &hex::encode(mock.wire),
        ] {
            assert!(!result.to_string().contains(text) && !log.contains(text));
        }
        if status != 200 {
            assert_eq!(result["error"], expected.1, "{pair:?}");
            assert!(result["settlement"].is_null());
            assert_eq!(log.as_bytes(), previous, "{pair:?}");
            continue;
        }
        if matches!(mode, Single) {
            assert!(secondary.calls.lock().unwrap().is_empty());
            assert!(result.get("witness").is_none() && result["settlement"]["balances"].is_null());
            continue;
        }
        for node in [&primary, &secondary] {
            let calls = node.calls.lock().unwrap();
            assert!(calls.iter().any(|m| m == "eth_getTransactionReceipt"));
            if a != Absent {
                for name in [
                    "eth_getBlockReceipts",
                    "eth_getRawTransactionByHash",
                    "eth_getCode",
                    "debug_traceCall",
                    "eth_getBalance",
                    "eth_call",
                ] {
                    assert!(calls.iter().any(|m| m == name), "{pair:?} missing {name}");
                }
            }
        }
        let (block, ..) = super::mined(mock.q, mock.build, mock.wire, a, None, None);
        let point = match (h, k) {
            (Behind, _) => Behind,
            (Further, Ahead) | (Ahead, Further) => Ahead,
            _ => At,
        }
        .tag(&block);
        assert_eq!(
            result["witnessCheckpoint"],
            json!({"blockNumber":point["number"],"blockHash":point["hash"]})
        );
        assert_eq!(
            result["witness"],
            json!({"sources":2,"matched":true,"finalizedTagCoversReceipt":a!=Absent&&h!=Behind})
        );
        assert_eq!(result["finalized"], false);
        assert_eq!(result["verified"], false);
        assert_eq!(
            result["status"],
            match a {
                Absent => "NOT_OBSERVED",
                Reverted => "REVERTED",
                _ => "SUCCESS",
            }
        );
        if a != Absent {
            let balances = &result["settlement"]["balances"];
            assert!(balances.is_object());
            if persistent {
                assert_eq!(
                    balances["poolAudit"],
                    primary.expected_balances["poolAudit"]
                );
            } else {
                assert!(balances.get("poolAudit").is_none());
            }
        }
        if persistent {
            assert!(!log.contains("witnessCheckpoint"));
            assert_eq!(result["journal"]["checkWitness"], true);
            assert_eq!(result["journal"]["checkBalances"], true);
            assert_eq!(result["journal"]["checkPoolBalances"], true);
            assert_eq!(result["journal"]["revision"], revision);
        }
    }
    println!(
        "synthetic Base {}: {} paired RPC scenarios",
        mock.q["kind"],
        scenarios.len()
    );
}
