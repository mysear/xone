//! Each row projects balances at the boundaries of the entire block.
//! Opposite trades affect both reserves, even in rows for reverted swaps.
use super::{quantity, Case, LfjFees};
use alloy_primitives::keccak256;
use num_bigint::BigUint;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use xone_simulation::lfj_settlement::{reconcile_block, Order};

#[path = "lfj_branch.rs"]
mod branch;
#[path = "lfj_journal.rs"]
mod journal;

const INITIAL_SQRT: u128 = 79248125116756817058366033865;

fn amount(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}

fn identify(block: &Value, hashes: &[String]) -> Vec<usize> {
    block["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            hashes
                .iter()
                .position(|h| h == row["receipt"]["transactionHash"].as_str().unwrap())
                .unwrap()
        })
        .collect()
}

fn orders_for<'a>(ids: &[usize], cases: &'a [Case], fees: &'a LfjFees) -> Vec<Order<'a>> {
    ids.iter()
        .map(|&i| Order {
            binding: &cases[i].latest["binding"],
            fees,
            signed: &cases[i].signed_transaction,
        })
        .collect()
}

pub(super) fn check(cases: &[Case], fees: &LfjFees, replay: &Value, mixed: bool) {
    let blocks = replay["blocks"].as_array().unwrap();
    assert_eq!(blocks.len(), 2);
    assert_ne!(blocks[0]["block"]["hash"], blocks[1]["block"]["hash"]);
    let hashes: Vec<_> = cases
        .iter()
        .map(|case| {
            let hash = keccak256(hex::decode(&case.signed_transaction[2..]).unwrap());
            format!("{hash:#x}")
        })
        .collect();
    let mut batches = Vec::new();
    let mut successes = BTreeSet::new();
    let mut shared_delivery = false;
    let mut repriced = false;
    let scope = if mixed {
        "LOCAL_LFJ_V3_BLOCK"
    } else {
        "LOCAL_LFJ_BLOCK"
    };
    let sell_index = |binding: &Value| {
        usize::from(
            binding["allowance"]["token"] != cases[0].latest["binding"]["allowance"]["token"],
        )
    };
    for (n, block) in blocks.iter().enumerate() {
        let rows = block["rows"].as_array().unwrap();
        let ids = identify(block, &hashes);
        assert_eq!(ids.len(), cases.len());
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), cases.len());
        let mut orders = orders_for(&ids, cases, fees);
        let reports =
            reconcile_block(&orders, block).unwrap_or_else(|e| panic!("LFJ block {n}: {}", e.0));
        assert_eq!(reports.len(), cases.len());
        let mut paid = [0u128; 2];
        let mut delivered = [0u128; 2];
        let mut mid_in = [0u128; 2];
        let mut mid_out = [0u128; 2];
        // The archived USDT/USDC pool starts inside a single liquidity range.
        let mut sqrt = BigUint::from(INITIAL_SQRT);
        let mut count = [0; 2];
        let mut gas = 0;
        for (i, &id) in ids.iter().enumerate() {
            let row = &rows[i];
            let receipt = &row["receipt"];
            let report = &reports[i];
            let latest = &cases[id].latest;
            let success = receipt["status"] == "0x1";
            let fee = u128::from(quantity(&receipt["gasUsed"]))
                * u128::from(quantity(&receipt["effectiveGasPrice"]));
            gas += quantity(&receipt["gasUsed"]);
            assert_eq!(quantity(&receipt["cumulativeGasUsed"]), gas);
            assert_eq!(report["transactionIndex"], i.to_string());
            assert_eq!(report["transactionHash"], hashes[id]);
            assert_eq!(report["bindingHash"], latest["bindingHash"]);
            assert_eq!(report["blockHash"], block["block"]["hash"]);
            assert_eq!(report["scope"], scope);
            assert_eq!(report["finalized"], false);
            assert_eq!(report["nativeFee"], fee.to_string());
            assert_eq!(
                amount(&row["before"]["native"]),
                amount(&row["after"]["native"]) + fee
            );
            assert_eq!(
                report["status"],
                if success { "SUCCEEDED" } else { "REVERTED" }
            );
            let token = sell_index(&latest["binding"]);
            let (spent, received) = if success {
                count[1 - token] += 1;
                successes.insert(id);
                if !mixed && id == 4 {
                    assert_eq!(receipt["logs"].as_array().unwrap().len(), 2);
                }
                let sim = &latest["lfjSimulation"];
                if mixed {
                    repriced |= check_fill(latest, report, receipt, &mut sqrt);
                }
                (
                    sim["spent"].as_str().unwrap(),
                    sim["received"].as_str().unwrap(),
                )
            } else {
                ("0", "0")
            };
            assert_eq!(report["spent"], spent);
            if !success || !mixed || latest["quoteKind"] == "EXACT_OUT" {
                assert_eq!(report["received"], received);
            }
            paid[token] += spent.parse::<u128>().unwrap();
            delivered[1 - token] += report["received"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            if mixed {
                let atoms = |key: &str| report[key].as_str().unwrap().parse::<u128>().unwrap();
                let gross = atoms("intermediateDelivered");
                let used = atoms("intermediateSpent");
                let refund = atoms("intermediateSurplus");
                assert_eq!(gross, used + refund);
                assert_eq!(refund, if success && id == 0 { 239 } else { 0 });
                if !success {
                    assert_eq!(gross, 0);
                }
                mid_out[token] += gross;
                mid_in[1 - token] += used;
                assert_eq!(
                    amount(&row["before"]["payerMid"]) + refund,
                    amount(&row["after"]["payerMid"])
                );
                assert_eq!(row["before"]["executorMid"], "997");
                assert_eq!(row["after"]["executorMid"], "997");
            }
            assert_eq!(
                amount(&row["before"]["payerSell"]),
                amount(&row["after"]["payerSell"]) + amount(&report["spent"])
            );
        }
        assert_eq!(quantity(&block["block"]["gasUsed"]), gas);
        let succeeded = count[0] + count[1];
        assert!((1..rows.len()).contains(&succeeded));
        if mixed {
            assert!(succeeded >= 2);
        }
        shared_delivery |= count.iter().any(|&n| n > 1);
        // Every order uses the same recipient. Compare independent token totals
        // against each projection, including orders that paid only gas.
        for (order, row) in orders.iter().zip(rows) {
            let token = sell_index(order.binding);
            let pools = if mixed {
                for (key, side) in [("firstMid", token), ("secondMid", 1 - token)] {
                    assert_eq!(
                        amount(&row["before"][key]) + mid_in[side],
                        amount(&row["after"][key]) + mid_out[side]
                    );
                }
                ["firstSell", "secondBuy"]
            } else {
                ["poolSell", "poolBuy"]
            };
            for (k, t) in [(pools[0], token), (pools[1], 1 - token)] {
                assert_eq!(
                    amount(&row["before"][k]) + paid[t],
                    amount(&row["after"][k]) + delivered[t]
                );
            }
            assert_eq!(
                amount(&row["before"]["recipientBuy"]) + delivered[1 - token],
                amount(&row["after"]["recipientBuy"])
            );
        }
        let rejected = reject_changes(&mut orders, block, mixed);
        println!("LFJ block {n}: {succeeded} succeeded, {} reverted, gas={gas}, paid={paid:?}, delivered={delivered:?}, {rejected} changes rejected",rows.len()-succeeded);
        batches.push((orders, reports));
    }
    assert!(shared_delivery);
    if mixed {
        assert_eq!(successes.len(), cases.len());
        assert!(repriced, "expected shared-pool ExactIn price impact");
    } else {
        assert!(successes.contains(&4) && successes.contains(&5));
    }
    journal::check(blocks, &batches);
    if mixed {
        branch::check(cases, fees, &hashes, replay["chains"].as_array().unwrap());
    }
}

// Recalculate ExactIn at the price left by the preceding V3 Swap, independently
// of the amount words in the event. These orders do not cross initialized ticks.
fn check_fill(latest: &Value, report: &Value, receipt: &Value, sqrt: &mut BigUint) -> bool {
    let bound = &latest["binding"];
    let first = bound["lfj_first"].as_bool().unwrap();
    let logs = receipt["logs"].as_array().unwrap();
    let v3 = if first {
        logs.last().unwrap()
    } else {
        &logs[0]
    };
    let data = hex::decode(&v3["data"].as_str().unwrap()[2..]).unwrap();
    let end = BigUint::from_bytes_be(&data[64..96]);
    let liquidity = BigUint::from(25701310185388u64);
    assert_eq!(BigUint::from_bytes_be(&data[96..128]), liquidity);
    let start = std::mem::replace(sqrt, end.clone());
    if latest["quoteKind"] == "EXACT_OUT" {
        assert_eq!(report["intermediateSpent"], bound["mid_input"]);
        assert_eq!(report["intermediateDelivered"], bound["mid_delivered"]);
        return false;
    }
    assert!(amount(&report["received"]) >= amount(&bound["min_output"]));
    assert_eq!(report["intermediateSpent"], report["intermediateDelivered"]);
    let scale = BigUint::from(1u32) << 96usize;
    let input = if first {
        assert_eq!(report["intermediateSpent"], bound["mid_input"]);
        amount(&bound["mid_input"])
    } else {
        amount(&bound["max_input"])
    };
    let net = input * 9999u32 / 10000u32;
    let output = if first {
        assert_eq!(end, &start + net * &scale / &liquidity);
        &liquidity * &scale * (&end - &start) / (&start * &end)
    } else {
        let denominator = &liquidity * &scale + net * &start;
        assert_eq!(
            end,
            (&liquidity * &scale * &start + &denominator - 1u32) / denominator
        );
        &liquidity * (&start - &end) / &scale
    };
    let (actual, quoted) = if first {
        ("received", "expected_output")
    } else {
        ("intermediateDelivered", "mid_delivered")
    };
    assert_eq!(amount(&report[actual]), output);
    println!(
        "LFJ/V3 ExactIn input={}, V3 quoted={}, actual={output}",
        bound["max_input"], bound[quoted]
    );
    report[actual] != bound[quoted]
}

fn reject_changes(orders: &mut [Order<'_>], block: &Value, mixed: bool) -> usize {
    assert!(reconcile_block(&orders[1..], block).is_err());
    orders.swap(0, 1);
    assert!(reconcile_block(orders, block).is_err());
    orders.swap(0, 1);
    let mut count = 2;
    let mut reject = |changed: &Value, name: &str| {
        assert!(
            reconcile_block(orders, changed).is_err(),
            "accepted altered {name}"
        );
        count += 1;
    };
    let mut changed = block.clone();
    changed["rows"].as_array_mut().unwrap().swap(0, 1);
    reject(&changed, "row order");
    let mut changed = block.clone();
    changed["block"]["transactions"][1] = block["block"]["transactions"][0].clone();
    reject(&changed, "repeated transaction");
    for (path, value) in [
        ("/rows/1/receipt/transactionIndex", json!("0x0")),
        (
            "/rows/1/receipt/cumulativeGasUsed",
            block["rows"][1]["receipt"]["gasUsed"].clone(),
        ),
        ("/rows/1/transaction/transactionIndex", json!("0x0")),
        (
            "/block/gasUsed",
            block["rows"][0]["receipt"]["gasUsed"].clone(),
        ),
        (
            "/rows/1/receipt/blockHash",
            json!(format!("0x{}", "ff".repeat(32))),
        ),
    ] {
        let mut changed = block.clone();
        let field = changed.pointer_mut(path).unwrap();
        assert_ne!(*field, value);
        *field = value;
        reject(&changed, path);
    }
    let mut changed = block.clone();
    let row = changed["rows"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .rev()
        .find(|r| r["receipt"]["status"] == "0x1")
        .unwrap();
    row["receipt"]["logs"][0]["logIndex"] = json!("0xffff");
    reject(&changed, "event index");
    let fields: &[&str] = if mixed {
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
    for &key in ["recipientBuy", "native", "nonce", "allowance", "payerSell"]
        .iter()
        .chain(fields)
    {
        let mut changed = block.clone();
        let field = &mut changed["rows"][1]["after"][key];
        *field = json!((amount(field) + 1u32).to_string());
        reject(&changed, key);
    }
    // Alter both ends equally: the row delta is preserved, but peers still
    // identify the true balance of this shared reserve.
    let shared: &[&str] = if mixed {
        &["firstMid", "secondMid", "executorMid", "secondBuy"]
    } else {
        &["poolBuy"]
    };
    for &key in shared {
        let mut changed = block.clone();
        for end in ["before", "after"] {
            let field = &mut changed["rows"][0][end][key];
            *field = json!((amount(field) + 1u32).to_string());
        }
        reject(&changed, "inconsistent shared reserve");
    }
    count
}
