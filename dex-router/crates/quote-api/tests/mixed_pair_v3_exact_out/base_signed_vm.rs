//! Mine the already checked envelope in a disposable Shanghai VM. This
//! cross-checks the token flow in the separate synthetic Jovian receipt tests.
use alloy_primitives::{keccak256, U256};
use serde_json::{json, Value};
use std::{
    env,
    path::PathBuf,
    process::{Command, Stdio},
};

const WETH: &str = "0x4200000000000000000000000000000000000006";

fn amount(value: &Value) -> U256 {
    U256::from_str_radix(value.as_str().unwrap(), 10).unwrap()
}

fn quantity(value: &Value) -> u64 {
    u64::from_str_radix(value.as_str().unwrap().strip_prefix("0x").unwrap(), 16).unwrap()
}

fn topic(value: &Value) -> String {
    format!("0x{:0>64}", &value.as_str().unwrap()[2..])
}

fn check_tokens(q: &Value, binding: &Value, budget: U256, row: &Value, success: bool) {
    let ctx = &q["executionBinding"];
    let before = &row["before"];
    let after = &row["after"];
    let dx = amount(&q["consumedIn"]);
    let dy = amount(&q["grossBuyAmount"]);
    assert_eq!(amount(&binding["max_input"]), dx);
    assert_eq!(amount(&binding["min_output"]), dy);
    assert_eq!(amount(&before["payerSell"]), budget);
    assert_eq!(amount(&before["recipientBuy"]), U256::ZERO);
    let allowance = if success { dx } else { dx - U256::from(1) };
    assert_eq!(amount(&before["allowance"]), allowance);
    let logs = row["receipt"]["logs"].as_array().unwrap();
    if !success {
        assert!(logs.is_empty());
        for field in ["payerSell", "recipientBuy", "allowance", "pools"] {
            assert_eq!(after[field], before[field]);
        }
        return;
    }
    assert_eq!(amount(&after["payerSell"]), budget - dx);
    assert_eq!(amount(&after["recipientBuy"]), dy);
    assert_eq!(amount(&after["allowance"]), U256::ZERO);
    let unused = if binding["exact_out"] == true {
        &q["unusedInputBudget"]
    } else {
        &q["refund"]
    };
    assert_eq!(amount(unused), budget - dx);
    let transfers = super::base_receipt::expected_transfers(q);
    let transfer_topic = &transfers[0]["topics"][0];
    let actual: Vec<_> = logs
        .iter()
        .filter(|l| l["topics"][0] == *transfer_topic)
        .collect();
    assert_eq!(actual.len(), 4);
    for (log, expected) in actual.iter().zip(transfers) {
        for field in ["address", "topics", "data"] {
            assert_eq!(log[field], expected[field]);
        }
    }
    let swap = format!(
        "{:#x}",
        keccak256(b"Swap(address,address,int256,int256,uint160,uint128,int24)")
    );
    let swaps: Vec<_> = logs.iter().filter(|l| l["topics"][0] == swap).collect();
    let routes = q["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    assert_eq!(swaps.len(), 2);
    for (route, log) in routes.iter().zip(swaps) {
        let path = if binding["exact_out"] == true {
            route
        } else {
            &route["path"]
        };
        let pool = path["edges"][0]["pool_id"].as_str().unwrap();
        let sold = amount(&route["amount_in"]);
        let bought = amount(&route["amount_out"]);
        let start = &before["pools"][pool];
        let end = &after["pools"][pool];
        assert_eq!(amount(&end["sell"]), amount(&start["sell"]) + sold);
        assert_eq!(amount(&end["buy"]) + bought, amount(&start["buy"]));
        assert_eq!(log["address"], pool);
        assert_eq!(
            log["topics"],
            json!([
                swap,
                topic(&binding["transaction"]["to"]),
                topic(&ctx["recipient"])
            ])
        );
        let output = bought.wrapping_neg();
        let (a, b) = if ctx["sellToken"] == WETH {
            (sold, output)
        } else {
            (output, sold)
        };
        let data = hex::decode(&log["data"].as_str().unwrap()[2..]).unwrap();
        assert_eq!(data.len(), 5 * 32);
        assert_eq!(U256::from_be_slice(&data[..32]), a);
        assert_eq!(U256::from_be_slice(&data[32..64]), b);
    }
}

pub(super) fn verify(q: &Value, registered: &Value, signed: &Value) {
    let binding = &registered["binding"];
    let budget = if binding["exact_out"] == true {
        &q["inputBudget"]
    } else {
        &q["consumedIn"]
    };
    let script = PathBuf::from(env::var_os("XONE_BASE_FEE_ORACLE").unwrap())
        .with_file_name("base_signed.cjs");
    let mut vm = Command::new("node")
        .arg(script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let tx = &registered["signedEnvelope"]["transactionHash"];
    serde_json::to_writer(
        vm.stdin.take().unwrap(),
        &json!({
            "signedTransaction":signed["signedTransaction"], "transactionHash":tx,
            "binding":binding, "budget":budget
        }),
    )
    .unwrap();
    let output = vm.wait_with_output().unwrap();
    assert!(output.status.success(), "Base local submission failed");
    let evidence: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (branch, success) in [("success", true), ("revert", false)] {
        let row = &evidence[branch];
        let r = &row["receipt"];
        let block = &row["block"];
        assert_eq!(r["transactionHash"], *tx);
        assert_eq!(block["transactions"], json!([tx]));
        assert_eq!(r["blockHash"], block["hash"]);
        assert_eq!(r["blockNumber"], block["number"]);
        assert_eq!(r["from"], binding["transaction"]["from"]);
        assert_eq!(r["to"], binding["transaction"]["to"]);
        assert_eq!(quantity(&r["status"]), u64::from(success));
        assert_eq!(quantity(&r["type"]), 2);
        assert_eq!(row["before"]["nonce"], "9");
        assert_eq!(row["after"]["nonce"], "10");
        let gas = quantity(&r["gasUsed"]);
        assert!((21_000..=600_000).contains(&gas));
        assert_eq!(r["gasUsed"], block["gasUsed"]);
        let base_fee = quantity(&block["baseFeePerGas"]);
        assert!(base_fee <= 7);
        let price = (base_fee + 5).min(7);
        assert_eq!(quantity(&r["effectiveGasPrice"]), price);
        let fee = gas * price;
        assert_eq!(
            row["before"]["native"],
            registered["opFees"]["estimate"]["nativeBalance"]
        );
        assert_eq!(
            amount(&row["before"]["native"]),
            amount(&row["after"]["native"]) + U256::from(fee)
        );
        check_tokens(q, binding, amount(budget), row, success);
        println!(
            "Base local Shanghai {} {} {branch}: gas={gas} fee={fee}, two-pool settlement checked",
            q["executionBinding"]["sellToken"], q["kind"]
        );
    }
}
