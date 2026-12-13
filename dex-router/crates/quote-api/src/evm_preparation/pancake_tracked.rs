//! Exercise the real journal against the two VM branches of each signed swap.
use super::{json, post, witness, Api, Observation, Rpc, StatusCode, Value, GENESIS, URI};
use crate::execution_receipts::Journal;
use std::sync::{Arc, Mutex};

pub(super) const PAGE: &str = "/v1/transactions/pancake-v3/tracked";

pub(super) async fn ok(api: &Api, uri: &str, request: &Value) -> Value {
    let (status, body) = post(api, uri, request, true).await;
    assert_eq!(status, StatusCode::OK, "{uri} {:?}", body["error"]);
    body
}

async fn conflict(api: &Api, payload: &Value) {
    let (status, body) = post(api, URI, payload, true).await;
    assert_eq!(status, StatusCode::CONFLICT, "{:?}", body["error"]);
    assert_eq!(body["error"], "RECEIPT_JOURNAL_CONFLICT");
}

pub(super) fn dual(first: &Rpc, second: &Rpc, obs: &Observation, covered: bool) {
    let height = witness::height(obs);
    let tag = if covered { height + 2 } else { height - 2 };
    first.observe(Some(witness::tagged(obs, tag)));
    second.observe(Some(witness::tagged(obs, height + 3)));
}

pub(super) fn expected(base: &Value, revision: u64, reorgs: u64) -> Value {
    let mut result = base.clone();
    let checked = base.get("witness").is_some();
    result["tracking"] = json!({
        "transactionHash":base["transactionHash"],"status":base["status"],
        "revision":revision,"reorganizations":reorgs,"checkBalances":checked,
        "checkWitness":checked,"checkFinality":checked,
        "blockNumber":base["receipt"]["blockNumber"],"blockHash":base["receipt"]["blockHash"],
        "coverage":base["finality"]["status"]
    });
    result
}

pub(super) async fn check(
    api: &Api,
    first: &Rpc,
    second: &Rpc,
    report: &Value,
    cases: &[Value],
    witnessed: &[Value],
) -> Value {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("pancake.journal");
    let open = || {
        let mut server = api.clone();
        server.receipts = Some(Arc::new(Mutex::new(Journal::open(&path, 8).unwrap())));
        server
    };
    // A fifth hash with no transaction lets the default page size overflow.
    let missing = json!(format!("0x{}", "ff".repeat(32)));
    let lookup = json!({"transactionHash":missing,"persist":true});
    let page = json!({"limit":4});
    let absent = Observation {
        hash: missing.clone(),
        ..Default::default()
    };
    first.observe(Some(absent));
    for (uri, payload) in [(PAGE, &page), (URI, &lookup)] {
        assert_eq!(
            post(api, uri, payload, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        let (status, body) = post(api, uri, payload, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "RECEIPT_JOURNAL_UNAVAILABLE");
    }

    let server = open();
    assert_eq!(
        ok(&server, PAGE, &json!({})).await,
        json!({"items":[],"nextAfter":null})
    );
    for payload in [
        json!({"limit":0}),
        json!({"limit":17}),
        json!({"limit":null}),
        json!({"after":missing}),
        json!({"after":format!("0x{:064x}", 0)}),
        json!({"after":"0xab"}),
        json!({"after":null}),
        json!({"persist":true}),
    ] {
        let (status, body) = post(&server, PAGE, &payload, true).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"], "INVALID_RECEIPT_REQUEST");
    }
    let base = ok(&server, URI, &json!({"transactionHash":missing})).await;
    assert_eq!(base["status"], "NOT_OBSERVED");
    assert_eq!(path.metadata().unwrap().len(), 0);
    let mut receipts = vec![ok(&server, URI, &lookup).await];
    assert_eq!(receipts[0], expected(&base, 1, 0));

    for (index, case) in cases.iter().enumerate() {
        let row = &report["results"][index];
        let success = &witnessed[2 * index];
        let reverted = &witnessed[2 * index + 1];
        assert_ne!(
            success["receipt"]["blockHash"],
            reverted["receipt"]["blockHash"]
        );
        let weak = json!({"transactionHash":case["transactionHash"],"persist":true});
        let strong = json!({"transactionHash":case["transactionHash"],"persist":true,
            "checkBalances":true,"checkWitness":true,"checkFinality":true});
        let mut before = Observation::new(case, &row["reverted"]);
        before.swap = reverted["swap"].clone();
        let mut after = Observation::new(case, &row["mined"]);
        after.swap = success["swap"].clone();

        // Even if every reference agrees, a mined swap cannot use block zero's hash.
        let mut invalid = after.clone();
        invalid.branch["block"]["hash"] = json!(GENESIS);
        invalid.branch["transaction"]["blockHash"] = json!(GENESIS);
        invalid.branch["receipt"]["blockHash"] = json!(GENESIS);
        for log in invalid.branch["receipt"]["logs"].as_array_mut().unwrap() {
            log["blockHash"] = json!(GENESIS);
        }
        first.observe(Some(invalid));
        let len = path.metadata().unwrap().len();
        let (status, body) = post(&server, URI, &weak, true).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(body["error"], "EVM_NODE_RECEIPT_MISMATCH");
        assert_eq!(path.metadata().unwrap().len(), len);

        // Start pending, then strengthen the stored checks when mined.
        let mut pending = before.clone();
        pending.branch["receipt"] = Value::Null;
        for key in ["blockHash", "blockNumber", "transactionIndex"] {
            pending.branch["transaction"][key] = Value::Null;
        }
        first.observe(Some(pending));
        let mut unmined = base.clone();
        unmined["status"] = json!("PENDING");
        unmined["transactionHash"] = case["transactionHash"].clone();
        unmined["swap"] = success["swap"].clone();
        assert_eq!(ok(&server, URI, &weak).await, expected(&unmined, 1, 0));
        dual(first, second, &before, false);
        assert_eq!(ok(&server, URI, &strong).await, expected(reverted, 2, 0));
        let len = path.metadata().unwrap().len();
        conflict(&server, &weak).await;
        // Changing both router balances conserves funds but contradicts
        // the stored balances of the same block.
        let mut changed = before.clone();
        for point in ["before", "after"] {
            changed.branch[point]["routerSell"] = json!("123456789");
        }
        dual(first, second, &changed, false);
        conflict(&server, &strong).await;
        assert_eq!(path.metadata().unwrap().len(), len);
        dual(first, second, &after, true);
        let saved = ok(&server, URI, &strong).await;
        assert_eq!(saved, expected(success, 3, 1));
        receipts.push(saved);
    }
    drop(server);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.iter().filter(|&&byte| byte == b'\n').count(), 13);
    for case in cases {
        let wire = case["signedTransaction"].as_str().unwrap();
        assert!(!std::str::from_utf8(&bytes).unwrap().contains(&wire[2..]));
    }
    let server = open();
    receipts.sort_by(|a, b| {
        a["transactionHash"]
            .as_str()
            .cmp(&b["transactionHash"].as_str())
    });
    let items: Vec<_> = receipts.iter().map(|r| &r["tracking"]).collect();
    let cursor = &items[3]["transactionHash"];
    let one = ok(&server, PAGE, &page).await;
    assert_eq!(one, json!({"items":&items[..4],"nextAfter":cursor}));
    assert_eq!(ok(&server, PAGE, &json!({})).await, one);
    let two = ok(&server, PAGE, &json!({"limit":4,"after":cursor})).await;
    assert_eq!(two, json!({"items":&items[4..],"nextAfter":null}));
    // After reopening, the same receipt is idempotent. A label rollback
    // or a different VM branch must not replace the covered observation.
    let first_case = &cases[0];
    let hash = &first_case["transactionHash"];
    let strong = json!({"transactionHash":hash,"persist":true,"checkBalances":true,
        "checkWitness":true,"checkFinality":true});
    let mut stored = Observation::new(first_case, &report["results"][0]["mined"]);
    stored.swap = witnessed[0]["swap"].clone();
    dual(first, second, &stored, true);
    assert_eq!(
        ok(&server, URI, &strong).await,
        expected(&witnessed[0], 3, 1)
    );
    dual(first, second, &stored, false);
    conflict(&server, &strong).await;
    stored.branch = report["results"][0]["reverted"].clone();
    dual(first, second, &stored, true);
    conflict(&server, &strong).await;
    assert!(bytes == std::fs::read(&path).unwrap());
    first.observe(None);
    second.observe(None);
    eprintln!("Pancake journal recovered 5 hashes across 2 pages after 4 reorgs and rejected 10 conflicting updates");
    json!({"pages":[one,two],"receipts":receipts})
}
