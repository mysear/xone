//! Temporary signatures stay in memory and are only piped to the local VM.
//! Keep these cases separate from the serializable fixed-grid report.
use super::signed::{self, Case};
use alloy_primitives::keccak256;
use serde_json::{json, Value};
use std::{
    ffi::OsStr,
    path::Path,
    process::{Command, Stdio},
};
use xone_execution_preparation::evm_rpc::LfjFees;
use xone_simulation::lfj_settlement::{reconcile, reconcile_mixed};

#[path = "lfj_block.rs"]
mod block;

pub(super) fn run(script: &OsStr, reports: &Path, cases: &[Case]) -> Vec<Value> {
    let mixed = cases[0].latest["executionAdapterVersion"] == "xone-lfj-v3/1";
    assert_eq!(cases.len(), if mixed { 5 } else { 6 });
    let cap = if mixed {
        signed::MIXED_CAP
    } else {
        signed::SINGLE_CAP
    };
    let mut command = Command::new("node");
    command.arg(script);
    if mixed {
        command.arg("--signed");
    }
    let mut child = command
        .arg(reports)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start LFJ signed VM");
    serde_json::to_writer(child.stdin.take().unwrap(), cases).unwrap();
    let output = child.wait_with_output().unwrap();
    for stream in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(stream).to_ascii_lowercase();
        for case in cases {
            let wire = &case.signed_transaction;
            assert!(
                !text.contains(&wire[wire.len() - 48..]),
                "signature leaked by VM"
            );
        }
    }
    assert!(
        output.status.success(),
        "LFJ signed VM failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    for expected in ["success", "allowance"] {
        let marker = format!("Wallet VM passed evm:43114 {expected}");
        let count = stderr.lines().filter(|line| *line == marker).count();
        assert_eq!(count, cases.len(), "{marker}");
        eprintln!("{marker} {count}");
    }
    let replay: Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut observations = replay["isolated"].as_array().unwrap().clone();
    let archived = replay["archived"].as_array().unwrap();
    assert_eq!(archived.len(), cases.len());
    assert_eq!(observations.len(), cases.len());
    let fees: LfjFees = serde_json::from_value(signed::fees(cap)).unwrap();
    for (index, (case, pair)) in cases.iter().zip(&mut observations).enumerate() {
        let wire = &case.signed_transaction;
        for (key, success) in [("success", true), ("revert", false)] {
            let observed = &pair[key];
            let binding = &case.latest["binding"];
            let settle = if mixed { reconcile_mixed } else { reconcile };
            let report = settle(binding, &fees, wire, observed)
                .unwrap_or_else(|e| panic!("LFJ case {index} {key}: {}", e.0));
            let original = &archived[index][key];
            let projected = pool_view(original, observed);
            let actual = settle(binding, &fees, wire, &projected)
                .unwrap_or_else(|e| panic!("LFJ archived case {index} {key}: {}", e.0));
            for field in [
                "transactionHash",
                "status",
                "spent",
                "received",
                "intermediateDelivered",
                "intermediateSpent",
                "intermediateSurplus",
            ] {
                assert_eq!(
                    actual[field], report[field],
                    "archived {index} {key} {field}"
                );
            }
            let other = &cases[(index + 1) % cases.len()].signed_transaction;
            assert!(settle(binding, &fees, other, observed).is_err());
            let receipt = &observed["receipt"];
            let before = &observed["before"];
            let tx_hash = keccak256(hex::decode(&wire[2..]).unwrap());
            let gas = quantity(&receipt["gasUsed"]);
            let price = quantity(&receipt["effectiveGasPrice"]);
            let timestamp = case.latest["snapshotRef"]["block"]["timestamp_ms"]
                .as_u64()
                .unwrap()
                / 1000;
            assert_eq!(quantity(&observed["block"]["timestamp"]), timestamp + 2);
            assert_eq!(before["nonce"], case.latest["lfjFees"]["nonce"]);
            assert_eq!(before["native"], case.latest["callerNativeBalance"]);
            assert_eq!(
                before["payerSell"],
                case.latest["callerBalance"]["observedBalance"]
            );
            let input = binding["max_input"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            assert_eq!(
                before["allowance"],
                (input - u128::from(!success)).to_string()
            );
            assert_eq!(report["transactionHash"], format!("{tx_hash:#x}"));
            assert_eq!(
                report["nativeFee"],
                (u128::from(gas) * u128::from(price)).to_string()
            );
            assert_eq!(
                report["status"],
                if success { "SUCCEEDED" } else { "REVERTED" }
            );
            if success {
                assert_eq!(report["spent"], case.latest["lfjSimulation"]["spent"]);
                assert_eq!(report["received"], case.latest["lfjSimulation"]["received"]);
                if !mixed && index == 4 {
                    let bins: Vec<_> = receipt["logs"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|log| {
                            let bytes = log["data"].as_str().unwrap();
                            u32::from_str_radix(&bytes[2..66], 16).unwrap()
                        })
                        .collect();
                    assert_eq!(bins, [8_375_828, 8_372_483]);
                }
            } else {
                assert_eq!(report["spent"], "0");
                assert_eq!(report["received"], "0");
            }
            if mixed {
                assert_eq!(before["executorMid"], "997");
                assert_eq!(observed["after"]["executorMid"], "997");
                for (field, amount) in [
                    ("intermediateDelivered", &binding["mid_delivered"]),
                    ("intermediateSpent", &binding["mid_input"]),
                    (
                        "intermediateSurplus",
                        &case.latest["lfjSimulation"]["intermediateSurplus"],
                    ),
                ] {
                    assert_eq!(
                        report[field],
                        if success {
                            amount.as_str().unwrap()
                        } else {
                            "0"
                        }
                    );
                }
                println!(
                    "LFJ/V3 case {index} {key}: mid delivered={}, spent={}, refunded={}",
                    report["intermediateDelivered"],
                    report["intermediateSpent"],
                    report["intermediateSurplus"]
                );
            }
            let rejected = 1 + reject_changes(binding, &fees, wire, observed, mixed);
            println!("LFJ signed VM case {index} {key}: gas={gas}, fee={}, spent={}, received={}, {rejected} changes rejected",
                report["nativeFee"], report["spent"], report["received"]);
        }
        pair["archived"] = archived[index].clone();
    }
    block::check(cases, &fees, &replay, mixed);
    observations
}

// The isolated reconciler expects only pool logs. Preserve the complete
// receipt separately for the HTTP checks, including the original log order.
fn pool_view(original: &Value, model: &Value) -> Value {
    let receipt = &original["receipt"];
    assert_eq!(original["block"]["timestamp"], model["block"]["timestamp"]);
    assert_eq!(original["before"], model["before"]);
    let mut expected = model["after"].clone();
    let fee = u128::from(quantity(&receipt["gasUsed"]))
        * u128::from(quantity(&receipt["effectiveGasPrice"]));
    let native = original["before"]["native"]
        .as_str()
        .unwrap()
        .parse::<u128>()
        .unwrap();
    expected["native"] = json!(native.checked_sub(fee).unwrap().to_string());
    assert_eq!(original["after"], expected);

    let transfer = format!("{:#x}", keccak256(b"Transfer(address,address,uint256)"));
    let approval = format!("{:#x}", keccak256(b"Approval(address,address,uint256)"));
    let mut pools = Vec::new();
    let mut transfers = 0;
    let logs = receipt["logs"].as_array().unwrap();
    for (i, log) in logs.iter().enumerate() {
        assert_eq!(quantity(&log["logIndex"]), i as u64);
        if let Some(removed) = log.get("removed") {
            assert_eq!(removed, false);
        }
        for field in [
            "blockHash",
            "blockNumber",
            "transactionHash",
            "transactionIndex",
        ] {
            assert_eq!(log[field], receipt[field]);
        }
        if log["topics"][0] == transfer {
            transfers += 1;
        } else if log["topics"][0] == approval {
            let remaining = original["after"]["allowance"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            assert_eq!(log["data"], format!("0x{remaining:064x}"));
        } else {
            let mut event = log.clone();
            event["logIndex"] = json!(format!("0x{:x}", pools.len()));
            pools.push(event);
        }
    }
    if receipt["status"] == "0x1" {
        assert!(transfers >= 2);
    } else {
        assert!(logs.is_empty());
    }
    let mut view = original.clone();
    view["receipt"]["logs"] = json!(pools);
    view
}

fn quantity(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().strip_prefix("0x").unwrap(), 16).unwrap()
}

fn reject_changes(
    binding: &Value,
    fees: &LfjFees,
    wire: &str,
    observed: &Value,
    mixed: bool,
) -> usize {
    let settle = if mixed { reconcile_mixed } else { reconcile };
    let mut count = 0;
    let mut reject = |plan: &Value, limits: &LfjFees, altered: &Value, field: &str| {
        assert!(
            settle(plan, limits, wire, altered).is_err(),
            "accepted changed {field}"
        );
        count += 1;
    };
    let domain = if mixed { "lfj-v3/1" } else { "lfj-single/1" };
    let fields: &[&str] = if mixed {
        &[
            "/allowance/amount",
            "/mid_input",
            "/mid_delivered",
            "/intermediate_surplus",
        ]
    } else {
        &["/allowance/amount"]
    };
    for field in fields {
        let mut changed = binding.clone();
        *changed.pointer_mut(field).unwrap() = json!("1");
        changed["binding_hash"] = json!("");
        changed["binding_hash"] = json!(xone_domain::hash(&(domain, &changed)).unwrap());
        reject(&changed, fees, observed, field);
    }
    let mut limits = fees.clone();
    limits.gas_limit += 1;
    reject(binding, &limits, observed, "gas limit");
    if observed["receipt"]["status"] == "0x1" {
        let logs = observed["receipt"]["logs"].as_array().unwrap();
        if mixed {
            assert!(logs.len() >= 2);
            let mut altered = observed.clone();
            altered["receipt"]["logs"].as_array_mut().unwrap().reverse();
            reject(binding, fees, &altered, "Swap order");
        }
        for i in 0..logs.len() {
            let mut altered = observed.clone();
            let log = &mut altered["receipt"]["logs"][i];
            let mut data = hex::decode(&log["data"].as_str().unwrap()[2..]).unwrap();
            data[63] ^= 1;
            log["data"] = json!(format!("0x{}", hex::encode(data)));
            reject(binding, fees, &altered, "Swap amount");
        }
    }
    for (path, replacement) in [
        ("/block/transactions", json!([])),
        (
            "/receipt/transactionHash",
            json!(format!("0x{}", "cc".repeat(32))),
        ),
        (
            "/receipt/status",
            json!(if observed["receipt"]["status"] == "0x1" {
                "0x0"
            } else {
                "0x1"
            }),
        ),
        ("/receipt/gasUsed", json!("0x5208")),
        ("/receipt/effectiveGasPrice", json!("0x1")),
        ("/transaction/from", binding["transaction"]["to"].clone()),
        ("/transaction/nonce", json!("0xa")),
        ("/transaction/input", json!("0x")),
    ] {
        let mut altered = observed.clone();
        let field = altered.pointer_mut(path).unwrap();
        assert_ne!(*field, replacement);
        *field = replacement;
        reject(binding, fees, &altered, path);
    }
    let pool_fields: &[&str] = if mixed {
        &[
            "payerMid",
            "executorMid",
            "firstSell",
            "firstMid",
            "secondMid",
            "secondBuy",
        ]
    } else {
        &["poolSell", "poolBuy"]
    };
    for &key in ["nonce", "native", "allowance", "payerSell", "recipientBuy"]
        .iter()
        .chain(pool_fields)
    {
        let mut altered = observed.clone();
        let balance = altered["after"][key]
            .as_str()
            .unwrap()
            .parse::<num_bigint::BigUint>()
            .unwrap();
        altered["after"][key] = json!((balance + 1u32).to_string());
        reject(binding, fees, &altered, key);
    }
    count
}
