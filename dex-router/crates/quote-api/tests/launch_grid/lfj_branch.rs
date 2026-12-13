//! Two competing local chains. Carry the price through the block boundary.
use super::{
    amount, check_fill, identify, orders_for, quantity, BigUint, Case, LfjFees, Order, INITIAL_SQRT,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fs, io::Write};
use xone_quote_api::LfjReplayJournal;

type Batch<'a> = (&'a [Order<'a>], &'a Value);

fn verify_chain(journal: &LfjReplayJournal, chain: &[Value], cases: &[Case], hashes: &[String]) {
    let mut seen = BTreeSet::new();
    let mut sqrt = BigUint::from(INITIAL_SQRT);
    let mut repriced = false;
    for (height, block) in chain.iter().enumerate() {
        let header = &block["block"];
        let stored = journal
            .load_branch(quantity(&header["number"]))
            .unwrap()
            .unwrap();
        assert_eq!(stored["blockHash"], header["hash"]);
        assert_eq!(stored["parentHash"], header["parentHash"]);
        let reports = stored["reports"].as_array().unwrap();
        let rows = block["rows"].as_array().unwrap();
        assert_eq!(rows.len(), reports.len());
        for ((report, row), id) in reports.iter().zip(rows).zip(identify(block, hashes)) {
            assert!(seen.insert(id));
            assert_eq!(report["transactionHash"], hashes[id]);
            let receipt = &row["receipt"];
            let fee = u128::from(quantity(&receipt["gasUsed"]))
                * u128::from(quantity(&receipt["effectiveGasPrice"]));
            assert_eq!(report["nativeFee"], fee.to_string());
            assert_eq!(
                amount(&row["before"]["native"]),
                amount(&row["after"]["native"]) + fee
            );
            if receipt["status"] == "0x1" {
                assert_eq!(report["status"], "SUCCEEDED");
                let changed = check_fill(&cases[id].latest, report, receipt, &mut sqrt);
                repriced |= height == 1 && changed;
                assert_eq!(
                    report["intermediateSurplus"],
                    if id == 0 { "239" } else { "0" }
                );
            } else {
                assert_eq!(report["status"], "REVERTED");
                assert_eq!(report["received"], "0");
            }
        }
    }
    assert_eq!(seen.len(), cases.len());
    assert!(repriced);
}

// Rebase a valid block without changing its transactions or their fee calculations.
fn relabel(block: &Value, height: u64, hash: &Value) -> Value {
    let mut next = block.clone();
    let number = json!(format!("0x{height:x}"));
    next["block"]["number"] = number.clone();
    next["block"]["hash"] = hash.clone();
    for row in next["rows"].as_array_mut().unwrap() {
        for key in ["receipt", "transaction"] {
            row[key]["blockNumber"] = number.clone();
            row[key]["blockHash"] = hash.clone();
        }
        for log in row["receipt"]["logs"].as_array_mut().unwrap() {
            log["blockNumber"] = number.clone();
            log["blockHash"] = hash.clone();
        }
    }
    next
}

fn reject_invalid_children(journal: &mut LfjReplayJournal, parent: Batch<'_>, child: Batch<'_>) {
    let height = quantity(&child.1["block"]["number"]);
    let mut wrong = child.1.clone();
    wrong["block"]["parentHash"] = parent.1["block"]["parentHash"].clone();
    assert!(journal.record_branch(&[(child.0, &wrong)], 1).is_err());
    let gap = relabel(child.1, height + 1, &child.1["block"]["hash"]);
    assert!(journal.record_branch(&[(child.0, &gap)], 1).is_err());
    let cycle = relabel(child.1, height, &parent.1["block"]["parentHash"]);
    assert!(journal.record_branch(&[(child.0, &cycle)], 1).is_err());
    // Both projections still balance within the child. Only continuity with
    // the preceding block rules out this phantom deposit.
    for field in ["executorMid", "recipientBuy"] {
        let mut changed = child.1.clone();
        for row in changed["rows"].as_array_mut().unwrap() {
            for end in ["before", "after"] {
                row[end][field] = json!((amount(&row[end][field]) + 1u32).to_string());
            }
        }
        assert!(
            journal.record_branch(&[(child.0, &changed)], 1).is_err(),
            "{field}"
        );
    }
    let mut repeated = relabel(parent.1, height, &child.1["block"]["hash"]);
    repeated["block"]["parentHash"] = parent.1["block"]["hash"].clone();
    repeated["block"]["timestamp"] = child.1["block"]["timestamp"].clone();
    assert!(journal.record_branch(&[(parent.0, &repeated)], 1).is_err());
}

pub(super) fn check(cases: &[Case], fees: &LfjFees, hashes: &[String], chains: &[Value]) {
    assert_eq!(chains.len(), 2);
    let a = chains[0].as_array().unwrap();
    let b = chains[1].as_array().unwrap();
    assert_eq!((a.len(), b.len()), (2, 2));
    assert_eq!(a[0]["block"]["parentHash"], b[0]["block"]["parentHash"]);
    assert_ne!(a[0]["block"]["hash"], b[0]["block"]["hash"]);
    let height = quantity(&a[0]["block"]["number"]);
    let orders: Vec<_> = a
        .iter()
        .chain(b)
        .map(|block| orders_for(&identify(block, hashes), cases, fees))
        .collect();
    let left = [(orders[0].as_slice(), &a[0]), (orders[1].as_slice(), &a[1])];
    let right = [(orders[2].as_slice(), &b[0]), (orders[3].as_slice(), &b[1])];
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("branches");
    let open = || LfjReplayJournal::open(&path).unwrap();
    let compare = |tip: &Value, block: &Value, rev: u64, replacements: u64| {
        assert_eq!(tip["tipHash"], block["block"]["hash"]);
        assert_eq!(
            tip["tipNumber"],
            quantity(&block["block"]["number"]).to_string()
        );
        assert_eq!(tip["revision"], rev);
        assert_eq!(tip["reorganizations"], replacements);
    };
    let mut journal = open();
    assert!(journal.branch_tip().unwrap().is_none());
    compare(&journal.record_branch(&left[..1], 0).unwrap(), &a[0], 1, 0);
    let original = fs::read(&path).unwrap();
    reject_invalid_children(&mut journal, left[0], left[1]);
    assert_eq!(original, fs::read(&path).unwrap());
    assert!(journal.load_branch(height + 1).unwrap().is_none());
    let second = journal.record_branch(&left[1..], 1).unwrap();
    compare(&second, &a[1], 2, 0);
    drop(journal);
    let mut journal = open();
    assert_eq!(journal.record_branch(&left[1..], 2).unwrap(), second);
    assert_eq!(journal.record_branch(&left[..1], 2).unwrap(), second);
    assert!(journal.record(left[0].0, left[0].1, 0).is_err());
    verify_chain(&journal, a, cases, hashes);
    assert!(journal.record_branch(&right[..1], 1).is_err());
    let parent = journal.record_branch(&right[..1], 2).unwrap();
    compare(&parent, &b[0], 3, 1);
    assert!(journal.load_branch(height + 1).unwrap().is_none());
    drop(journal);
    let mut journal = open();
    assert_eq!(journal.branch_tip().unwrap().unwrap(), parent);
    assert!(journal.load_branch(height + 1).unwrap().is_none());
    assert!(journal.record_branch(&left[1..], 3).is_err());
    let fourth = journal.record_branch(&right[1..], 3).unwrap();
    compare(&fourth, &b[1], 4, 1);
    verify_chain(&journal, b, cases, hashes);
    let previous = fs::read(&path).unwrap();
    // An archived parent cannot acquire different evidence after displacement.
    let mut conflict = a[0].clone();
    for end in ["before", "after"] {
        let native = &mut conflict["rows"][0][end]["native"];
        *native = json!((amount(native) + 1u32).to_string());
    }
    assert!(journal.record_branch(&[(left[0].0, &conflict)], 4).is_err());
    let mut broken = a[1].clone();
    broken["rows"][0]["receipt"]["gasUsed"] = json!("0x0");
    assert!(journal
        .record_branch(&[left[0], (left[1].0, &broken)], 4)
        .is_err());
    assert_eq!(journal.branch_tip().unwrap().unwrap(), fourth);
    assert_eq!(previous, fs::read(&path).unwrap());
    let fifth = journal.record_branch(&left, 4).unwrap();
    compare(&fifth, &a[1], 5, 2);
    drop(journal);
    let complete = fs::read_to_string(&path).unwrap();
    assert_eq!(complete.lines().count(), 5);
    for case in cases {
        assert!(!complete.contains(&case.signed_transaction[2..]));
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"partial\":")
        .unwrap();
    let journal = open();
    assert_eq!(journal.branch_tip().unwrap().unwrap(), fifth);
    verify_chain(&journal, a, cases, hashes);
    drop(journal);
    assert_eq!(fs::read_to_string(&path).unwrap(), complete);
    let damaged = complete.replacen("SUCCEEDED", "REVERTED", 1);
    assert_ne!(damaged, complete);
    fs::write(&path, damaged).unwrap();
    assert!(LfjReplayJournal::open(&path).is_err());
    println!("LFJ/V3 branches: 2 heights, 5 revisions, 2 replacements, descendant removal, restart and atomic recovery checked");
}
