//! Temporary signatures stay in memory and are only piped to the local VM.
//! Keep these cases separate from the serializable fixed-grid report.
use super::signed;
use alloy_primitives::keccak256;
use serde::Serialize;
use serde_json::{json, Value};
use std::{
    ffi::OsStr,
    path::Path,
    process::{Command, Stdio},
};
use xone_execution_preparation::evm_rpc::LfjFees;
use xone_simulation::lfj_settlement::reconcile;

#[path = "lfj_block.rs"]
mod block;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Case {
    pub latest: Value,
    pub signed_transaction: String,
}

pub(super) fn run(script: &OsStr, reports: &Path, cases: &[Case]) {
    let mut child = Command::new("node")
        .arg(script)
        .arg(reports)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("start LFJ signed VM");
    serde_json::to_writer(child.stdin.take().unwrap(), cases).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "LFJ signed VM failed");
    let replay: Value = serde_json::from_slice(&output.stdout).unwrap();
    let observations = replay["isolated"].as_array().unwrap();
    assert_eq!(observations.len(), cases.len());
    let stdout = std::str::from_utf8(&output.stdout)
        .unwrap()
        .to_ascii_lowercase();
    let fees: LfjFees = serde_json::from_value(signed::fees()).unwrap();
    for (index, (case, pair)) in cases.iter().zip(observations).enumerate() {
        let wire = &case.signed_transaction;
        assert!(!stdout.contains(&wire[2..]));
        for (key, success) in [("success", true), ("revert", false)] {
            let observed = &pair[key];
            let binding = &case.latest["binding"];
            let report = reconcile(binding, &fees, wire, observed)
                .unwrap_or_else(|e| panic!("LFJ case {index} {key}: {}", e.0));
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
                if index == 4 {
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
            let rejected = reject_changes(binding, &fees, wire, observed);
            println!("LFJ signed VM case {index} {key}: gas={gas}, fee={}, spent={}, received={}, {rejected} changes rejected",
                report["nativeFee"], report["spent"], report["received"]);
        }
    }
    let blocks = replay["blocks"].as_array().unwrap();
    block::check(cases, &fees, blocks);
}

fn quantity(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().strip_prefix("0x").unwrap(), 16).unwrap()
}

fn reject_changes(binding: &Value, fees: &LfjFees, wire: &str, observed: &Value) -> usize {
    let mut count = 0;
    let mut reject = |plan: &Value, limits: &LfjFees, altered: &Value, field: &str| {
        assert!(
            reconcile(plan, limits, wire, altered).is_err(),
            "accepted changed {field}"
        );
        count += 1;
    };
    let mut changed = binding.clone();
    changed["allowance"]["amount"] = json!("1");
    changed["binding_hash"] = json!("");
    changed["binding_hash"] = json!(xone_domain::hash(&("lfj-single/1", &changed)).unwrap());
    reject(&changed, fees, observed, "rehashed allowance");
    let mut limits = fees.clone();
    limits.gas_limit += 1;
    reject(binding, &limits, observed, "gas limit");
    if observed["receipt"]["status"] == "0x1" {
        let mut altered = observed.clone();
        let log = &mut altered["receipt"]["logs"][0];
        let mut data = hex::decode(&log["data"].as_str().unwrap()[2..]).unwrap();
        data[63] ^= 1;
        log["data"] = json!(format!("0x{}", hex::encode(data)));
        reject(binding, fees, &altered, "Swap input");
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
    for key in [
        "nonce",
        "native",
        "allowance",
        "payerSell",
        "recipientBuy",
        "poolSell",
        "poolBuy",
    ] {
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
