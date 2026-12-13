//! Each row projects balances at the boundaries of the entire block.
//! Opposite trades affect both reserves, even in rows for reverted swaps.
use super::{quantity, Case, LfjFees};
use alloy_primitives::keccak256;
use num_bigint::BigUint;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use xone_simulation::lfj_settlement::{reconcile_block, Order};

#[path = "lfj_journal.rs"]
mod journal;

fn amount(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}

pub(super) fn check(cases: &[Case], fees: &LfjFees, blocks: &[Value]) {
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
    let sell_index = |binding: &Value| {
        usize::from(
            binding["allowance"]["token"] != cases[0].latest["binding"]["allowance"]["token"],
        )
    };
    for (n, block) in blocks.iter().enumerate() {
        let rows = block["rows"].as_array().unwrap();
        let ids: Vec<_> = rows
            .iter()
            .map(|row| {
                hashes
                    .iter()
                    .position(|h| h == row["receipt"]["transactionHash"].as_str().unwrap())
                    .unwrap()
            })
            .collect();
        assert_eq!(ids.len(), cases.len());
        assert_eq!(ids.iter().collect::<BTreeSet<_>>().len(), cases.len());
        let mut orders: Vec<_> = ids
            .iter()
            .map(|&i| Order {
                binding: &cases[i].latest["binding"],
                fees,
                signed: &cases[i].signed_transaction,
            })
            .collect();
        let reports =
            reconcile_block(&orders, block).unwrap_or_else(|e| panic!("LFJ block {n}: {}", e.0));
        assert_eq!(reports.len(), cases.len());
        let mut paid = [0u128; 2];
        let mut delivered = [0u128; 2];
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
            assert_eq!(report["scope"], "LOCAL_LFJ_BLOCK");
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
                if id == 4 {
                    assert_eq!(receipt["logs"].as_array().unwrap().len(), 2);
                }
                let sim = &latest["lfjSimulation"];
                (
                    sim["spent"].as_str().unwrap(),
                    sim["received"].as_str().unwrap(),
                )
            } else {
                ("0", "0")
            };
            assert_eq!(report["spent"], spent);
            assert_eq!(report["received"], received);
            paid[token] += spent.parse::<u128>().unwrap();
            delivered[1 - token] += received.parse::<u128>().unwrap();
            assert_eq!(
                amount(&row["before"]["payerSell"]),
                amount(&row["after"]["payerSell"]) + amount(&report["spent"])
            );
        }
        assert_eq!(quantity(&block["block"]["gasUsed"]), gas);
        let succeeded = count[0] + count[1];
        assert!((1..rows.len()).contains(&succeeded));
        shared_delivery |= count.iter().any(|&n| n > 1);
        // Every order uses the same recipient. Compare independent token totals
        // against each projection, including orders that paid only gas.
        for (order, row) in orders.iter().zip(rows) {
            let token = sell_index(order.binding);
            for (k, t) in [("poolSell", token), ("poolBuy", 1 - token)] {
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
        let rejected = reject_changes(&mut orders, block);
        println!("LFJ block {n}: {succeeded} succeeded, {} reverted, gas={gas}, paid={paid:?}, delivered={delivered:?}, {rejected} changes rejected",rows.len()-succeeded);
        batches.push((orders, reports));
    }
    assert!(successes.contains(&4) && successes.contains(&5) && shared_delivery);
    journal::check(blocks, &batches);
}

fn reject_changes(orders: &mut [Order<'_>], block: &Value) -> usize {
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
    for key in [
        "poolSell",
        "poolBuy",
        "recipientBuy",
        "native",
        "nonce",
        "allowance",
        "payerSell",
    ] {
        let mut changed = block.clone();
        let field = &mut changed["rows"][1]["after"][key];
        *field = json!((amount(field) + 1u32).to_string());
        reject(&changed, key);
    }
    // Alter both ends equally: the row delta is preserved, but peers still
    // identify the true balance of this shared reserve.
    let mut changed = block.clone();
    for end in ["before", "after"] {
        let field = &mut changed["rows"][0][end]["poolBuy"];
        *field = json!((amount(field) + 1u32).to_string());
    }
    reject(&changed, "inconsistent shared reserve");
    count
}
