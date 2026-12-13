//! Mine the already checked envelope in a disposable Shanghai VM. This
//! feeds its measured gas and logs into the synthetic Jovian receipt tests.
use alloy_primitives::{keccak256, U256};
use serde_json::{json, Value};
#[path = "base_signed_proofs.rs"]
mod proofs;
use std::{
    env,
    path::PathBuf,
    process::{Command, Stdio},
};

const WETH: &str = "0x4200000000000000000000000000000000000006";
const SIGNED_GAS_LIMIT: u64 = 600_000;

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
    let routes = q["routes"].as_array().unwrap();
    let cap = amount(&binding["max_input"]);
    assert_eq!(amount(&binding["allowance"]["amount"]), cap);
    assert_eq!(amount(&binding["min_output"]), amount(&q["minBuyAmount"]));
    assert!(cap <= budget && dx <= cap && amount(&q["minBuyAmount"]) <= dy);
    if binding["exact_out"] == true {
        assert_eq!(amount(&q["maxSellAmount"]), cap);
        assert_eq!(amount(&q["minBuyAmount"]), dy);
    } else {
        assert_eq!(cap, dx);
    }
    for point in [before, after] {
        assert_eq!(point["pools"].as_object().unwrap().len(), routes.len());
    }
    assert_eq!(amount(&before["payerSell"]), budget);
    assert_eq!(amount(&before["recipientBuy"]), U256::ZERO);
    let allowance = if success { cap } else { dx - U256::from(1) };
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
    assert_eq!(amount(&after["allowance"]), cap - dx);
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
    assert_eq!(actual.len(), routes.len() * 2);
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
    assert_eq!(swaps.len(), routes.len());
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

pub(super) fn verify(q: &Value, registered: &Value, signed: &Value) -> Option<Value> {
    let (image, config, legs) = match registered["executionAdapterVersion"].as_str().unwrap() {
        "xone-base-slipstream/1" => (
            "XONE_BASE_SLIPSTREAM_SIGNED_IMAGE",
            "XONE_BASE_SLIPSTREAM_EXECUTOR_JSON",
            1,
        ),
        "xone-base-v3-split/1" => ("XONE_BASE_SIGNED_IMAGE", "XONE_BASE_SPLIT_EXECUTOR_JSON", 2),
        _ => panic!("unexpected Base executor"),
    };
    env::var_os(image)?;
    assert_eq!(q["routes"].as_array().unwrap().len(), legs);
    let compiled: Value = serde_json::from_str(&env::var(config).unwrap()).unwrap();
    let binding = &registered["binding"];
    assert_eq!(compiled["config"], binding["executor"]);
    let runtime = hex::decode(&compiled["runtime"].as_str().unwrap()[2..]).unwrap();
    use sha2::{Digest, Sha256};
    assert_eq!(
        hex::encode(Sha256::digest(&runtime)),
        binding["executor"]["code_sha256"]
    );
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
            "build":registered, "budget":budget
        }),
    )
    .unwrap();
    let output = vm.wait_with_output().unwrap();
    assert!(output.status.success(), "Base local submission failed");
    let mut evidence: Value = serde_json::from_slice(&output.stdout).unwrap();
    for (branch, success) in [("success", true), ("revert", false)] {
        let row = &mut evidence[branch];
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
        assert!((21_000..=SIGNED_GAS_LIMIT).contains(&gas));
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
        proofs::verify(q, binding, signed, row, keccak256(&runtime));
        check_tokens(q, binding, amount(budget), row, success);
        row["signedEstimate"] = registered["signedEnvelope"]["fees"]["cost"].clone();
        row["bindingHash"] = registered["bindingHash"].clone();
        row["inputLimit"] = binding["max_input"].clone();
        println!(
            "Base local Shanghai {} {} {branch}: gas={gas} fee={fee}, pools={legs} spent={} received={} allowance_after={}",
            q["executionBinding"]["sellToken"], q["kind"],
            amount(&row["before"]["payerSell"]) - amount(&row["after"]["payerSell"]),
            amount(&row["after"]["recipientBuy"]) - amount(&row["before"]["recipientBuy"]),
            row["after"]["allowance"]
        );
    }
    Some(evidence)
}

// Compare the HTTP reconciliation with the actual balance deltas, including
// the zero token flow of a revert. Only execution gas is paid in Shanghai.
pub(super) fn check_http(row: &Value, result: &Value) {
    let receipt = &row["receipt"];
    let before = &row["before"];
    let after = &row["after"];
    let settled = &result["settlement"];
    let success = receipt["status"] == "0x1";
    assert_eq!(result["transactionHash"], receipt["transactionHash"]);
    assert_eq!(result["bindingHash"], row["bindingHash"]);
    assert_eq!(
        result["status"],
        if success { "SUCCESS" } else { "REVERTED" }
    );
    assert_eq!(settled["status"], result["status"]);
    let spent = amount(&before["payerSell"]) - amount(&after["payerSell"]);
    let received = amount(&after["recipientBuy"]) - amount(&before["recipientBuy"]);
    assert_eq!(amount(&settled["spent"]), spent);
    assert_eq!(amount(&settled["received"]), received);
    assert_eq!(
        amount(&before["allowance"]) - amount(&after["allowance"]),
        spent
    );
    // Both branches use the same signed cap. The failing branch is funded
    // with an allowance one unit below actual required input.
    let cap = amount(&row["inputLimit"]);
    assert_eq!(amount(&settled["unspentLimit"]), cap - spent);
    let swap = format!(
        "{:#x}",
        keccak256(b"Swap(address,address,int256,int256,uint160,uint128,int24)")
    );
    let swaps = receipt["logs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|log| log["topics"][0] == swap);
    let legs = settled["legs"].as_array().unwrap();
    assert_eq!(
        legs.len(),
        if success {
            before["pools"].as_object().unwrap().len()
        } else {
            0
        }
    );
    assert_eq!(legs.len(), swaps.clone().count());
    for (leg, log) in legs.iter().zip(swaps) {
        let pool = log["address"].as_str().unwrap();
        let start = &before["pools"][pool];
        let end = &after["pools"][pool];
        assert_eq!(leg["pool"], pool);
        assert_eq!(
            amount(&leg["spent"]),
            amount(&end["sell"]) - amount(&start["sell"])
        );
        assert_eq!(
            amount(&leg["received"]),
            amount(&start["buy"]) - amount(&end["buy"])
        );
    }

    let gas = quantity(&receipt["gasUsed"]);
    let price = quantity(&receipt["effectiveGasPrice"]);
    let fees = &settled["fees"];
    let estimate = &row["signedEstimate"];
    assert_eq!(settled["gasUsed"], gas);
    assert_eq!(settled["feeModel"], "JOVIAN");
    assert_eq!(fees["effective_gas_price"], price.to_string());
    assert_eq!(fees["execution_fee"], (gas * price).to_string());
    assert_eq!(
        amount(&fees["execution_fee"]),
        amount(&before["native"]) - amount(&after["native"])
    );
    // The same signed bytes and deposit attributes determine the L1 fee.
    // Reprice the operator charge at actual gas with scalar 1 and constant 17.
    for field in [
        "encoded_transaction_sha256",
        "attributes_sha256",
        "l1_data_fee",
        "maximum_funding",
    ] {
        assert_eq!(fees[field], estimate[field], "{field}");
    }
    let operator = gas * 100 + 17;
    assert_eq!(fees["operator_fee"], operator.to_string());
    let l1 = amount(&estimate["l1_data_fee"]);
    let gross = U256::from(gas * price + operator) + l1;
    assert_eq!(amount(&fees["gross_charge"]), gross);
    // The upfront execution debit uses the effective price at inclusion.
    let operator_reserve = SIGNED_GAS_LIMIT * 100 + 17;
    let upfront = U256::from(SIGNED_GAS_LIMIT * price + operator_reserve) + l1;
    assert_eq!(
        fees["operator_gas_limit_reserve"],
        operator_reserve.to_string()
    );
    assert_eq!(amount(&fees["upfront_charge"]), upfront);
    assert_eq!(amount(&fees["total_gas_refund"]), upfront - gross);
    println!(
        "Base Jovian HTTP {}: measured gas={gas}, L1={}, operator={operator}, gross={gross}",
        result["status"], estimate["l1_data_fee"]
    );
}
