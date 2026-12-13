//! Exercise atomic recovery with the two real competing local VM blocks.
use super::{amount, quantity};
use serde_json::{json, Value};
use std::{fs, io::Write};
use xone_quote_api::LfjReplayJournal;
use xone_simulation::lfj_settlement::{reconcile_block, Order};

pub(super) fn check(blocks: &[Value], batches: &[(Vec<Order<'_>>, Vec<Value>)]) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lfj-receipts");
    let height = quantity(&blocks[0]["block"]["number"]);
    assert_eq!(quantity(&blocks[1]["block"]["number"]), height);
    let (a, first) = &batches[0];
    let (b, _) = &batches[1];
    let open = || LfjReplayJournal::open(&path).unwrap();
    let data = || fs::read_to_string(&path).unwrap();
    let compare = |value: &Value, n: usize| {
        assert_eq!(value["revision"], (n + 1) as u64);
        assert_eq!(value["reorganizations"], n as u64);
        assert_eq!(value["blockHash"], blocks[n]["block"]["hash"]);
        assert_eq!(value["blockNumber"], height.to_string());
        assert_eq!(value["reports"], json!(batches[n].1));
    };
    let mut journal = open();
    assert!(journal.load(height).unwrap().is_none());
    let original = journal.record(a, &blocks[0], 0).unwrap();
    compare(&original, 0);
    let initial = data();
    assert_eq!(initial.lines().count(), 1);
    drop(journal);

    let mut journal = open();
    assert_eq!(journal.load(height).unwrap().as_ref(), Some(&original));
    assert_eq!(journal.record(a, &blocks[0], 1).unwrap(), original);
    assert!(journal.record(b, &blocks[1], 0).is_err());
    // A valid new observation cannot replace evidence under the same hash.
    let mut conflict = blocks[0].clone();
    for end in ["before", "after"] {
        let value = &mut conflict["rows"][0][end]["native"];
        *value = json!((amount(value) + 1u32).to_string());
    }
    let alternate = reconcile_block(a, &conflict).unwrap();
    assert_ne!(&alternate, first);
    assert!(journal.record(a, &conflict, 1).is_err());
    // Damage the final row so an incremental writer would leave a prefix.
    let mut invalid = blocks[1].clone();
    invalid["rows"][b.len() - 1]["receipt"]["cumulativeGasUsed"] = json!("0x0");
    assert!(journal.record(b, &invalid, 1).is_err());
    assert_eq!(journal.load(height).unwrap().as_ref(), Some(&original));
    assert!(data() == initial);

    let replacement = journal.record(b, &blocks[1], 1).unwrap();
    compare(&replacement, 1);
    assert!(journal.record(a, &blocks[0], 1).is_err());
    drop(journal);
    let complete = data();
    assert_eq!(complete.lines().count(), 2);
    assert!(complete.starts_with(&initial));
    assert!(!complete.contains("signedTransaction"));
    for order in a {
        assert!(!complete.to_ascii_lowercase().contains(&order.signed[2..]));
    }
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"{\"partial\":")
        .unwrap();
    let mut journal = open();
    assert_eq!(journal.load(height).unwrap().as_ref(), Some(&replacement));
    assert!(journal.load(height + 1).unwrap().is_none());
    assert_eq!(journal.record(b, &blocks[1], 2).unwrap(), replacement);
    assert!(data() == complete);
    // Recovery must remember the evidence for a displaced block as well.
    assert!(journal.record(a, &conflict, 2).is_err());
    assert_eq!(journal.load(height).unwrap().as_ref(), Some(&replacement));
    assert!(data() == complete);
    // Reopening the old branch is a fresh revision, never stale success.
    let restored = journal.record(a, &blocks[0], 2).unwrap();
    assert_eq!(restored["revision"], 3);
    assert_eq!(restored["reorganizations"], 2);
    assert_eq!(restored["reports"], json!(first));
    drop(journal);
    assert_eq!(open().load(height).unwrap(), Some(restored));

    let corrupted = data().replacen("SUCCEEDED", "REVERTED", 1);
    assert!(corrupted != data());
    fs::write(&path, corrupted).unwrap();
    assert!(LfjReplayJournal::open(&path).is_err());
    println!("LFJ journal: 3 revisions, 2 replacements, retry, stale write, conflicting observation, invalid last receipt, restart, torn tail and complete corruption checked");
}
