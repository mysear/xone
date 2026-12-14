//! Two separate loopback RPCs report the same signed execution. Only the
//! primary receives a send. Each node has its own mutable copy of the ledger.
use super::{
    call,
    tracked::{page, signed_request, submit},
    Bank,
};
use serde_json::{json, Value};
use std::path::Path;
use xone_execution_preparation::solana_rpc_fingerprint;
use xone_quote_api::Api;

fn check_witness(receipt: &Value, primary: &str, secondary: &str) {
    let proof = &receipt["witness"];
    assert_eq!(proof["primaryFingerprint"], solana_rpc_fingerprint(primary));
    assert_eq!(
        proof["witnessFingerprint"],
        solana_rpc_fingerprint(secondary)
    );
    assert_eq!(proof["slot"], receipt["slot"]);
    let block = &proof["block"];
    let anchor = &receipt["feePreflight"]["finalizedBlockReview"]["accountBlock"];
    let ancestry = block["ancestry"].as_array().unwrap();
    assert_eq!(ancestry.len(), 3);
    assert_eq!(ancestry[0]["slot"], anchor["slot"]);
    assert_eq!(ancestry[0]["blockhash"], anchor["blockhash"]);
    for (i, header) in ancestry.iter().enumerate() {
        let next = ancestry.get(i + 1).unwrap_or(block);
        assert_eq!(
            header["slot"],
            anchor["slot"].as_u64().unwrap() + 2 * i as u64
        );
        assert_eq!(header["slot"], next["parentSlot"]);
        assert_eq!(header["blockhash"], next["previousBlockhash"]);
    }
    assert_eq!(block["parentSlot"], receipt["slot"].as_u64().unwrap() - 2);
    assert_eq!(block["blockhash"], bs58::encode([9; 32]).into_string());
    assert_eq!(
        block["previousBlockhash"],
        bs58::encode([10; 32]).into_string()
    );
    assert_eq!(block["signaturesHash"].as_str().unwrap().len(), 64);
    assert!(!block
        .to_string()
        .contains(receipt["signature"].as_str().unwrap()));
    assert_eq!(receipt["confirmationStatus"], "finalized");
    let hash = proof["observationHash"].as_str().unwrap();
    assert_eq!(receipt["legacyObservationHash"].as_str().unwrap().len(), 64);
    assert_ne!(receipt["legacyObservationHash"], hash);
    assert_eq!(hash.len(), 64);
    assert!(hash.bytes().all(|b| b.is_ascii_hexdigit()));
    let public = receipt.to_string();
    assert!(!public.contains(primary) && !public.contains(secondary));
}

fn rehash_entry(entry: &mut Value) {
    let digest = xone_domain::hash(&json!([
        entry["sequence"],
        entry["previousHash"],
        entry["receipt"]
    ]))
    .unwrap();
    entry["entryHash"] = json!(digest);
}

pub(super) fn copy_journal(source: &Path, dest: &Path, mut transform: impl FnMut(&mut Value)) {
    let mut previous = None;
    let mut output = String::new();
    for line in std::fs::read_to_string(source).unwrap().lines() {
        let mut entry: Value = serde_json::from_str(line).unwrap();
        if let Some(hash) = previous {
            entry["previousHash"] = hash;
        }
        transform(&mut entry["receipt"]);
        rehash_entry(&mut entry);
        previous = Some(entry["entryHash"].clone());
        output.push_str(&entry.to_string());
        output.push('\n');
    }
    std::fs::write(dest, output).unwrap();
}

// Keep a valid hash chain of repeated observations and leave exactly 128 KiB.
fn fill_journal(path: &Path, slot: u64) {
    const ROW: usize = 64 << 10;
    let original = std::fs::read_to_string(path).unwrap();
    let mut lines = original.lines();
    let first = lines.next().unwrap();
    let mut entry: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    assert!(lines.next().is_none());
    assert_eq!(entry["receipt"]["state"], "SUBMITTED");
    let mut bytes = first.as_bytes().to_vec();
    bytes.resize(ROW - 1, b' ');
    bytes.push(b'\n');
    for index in 2..=254 {
        // Dispatch happens once. Subsequent polls can see the same execution
        // at processed commitment until both nodes report finality.
        if index == 3 {
            entry["receipt"]["state"] = json!("PROCESSED");
            entry["receipt"]["confirmationStatus"] = json!("processed");
            entry["receipt"]["slot"] = json!(slot);
        }
        if index > 2 {
            entry["sequence"] = json!(index);
            entry["previousHash"] = entry["entryHash"].clone();
            rehash_entry(&mut entry);
        }
        serde_json::to_writer(&mut bytes, &entry).unwrap();
        assert!(bytes.len() < index * ROW);
        bytes.resize(index * ROW - 1, b' ');
        bytes.push(b'\n');
    }
    std::fs::write(path, bytes).unwrap();
}

#[tokio::test]
async fn near_full_journal_refuses_a_new_send_but_settles_the_previous_one() {
    let bank = Bank::token2022(1);
    let witness = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let (other, witness_task) = witness.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("receipts.ndjson");
    let (config, snapshot) = configured(&bank, &[url.clone(), other.clone()], &journal);
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot.clone()).unwrap();
    let sent = submit(&api, &bank, "1000").await;
    drop(api);
    bank.include_after_preparation();
    let signature = sent["signature"].as_str().unwrap();
    let slot = bank.transactions.lock().unwrap()[signature]["slot"]
        .as_u64()
        .unwrap();
    fill_journal(&journal, slot);
    let before = std::fs::read(&journal).unwrap();
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let (path, payload, _) = signed_request(&api, &bank, "999").await;
    let (status, response) = call(&api, &path, payload).await;
    assert_eq!(status, 507);
    assert_eq!(response["error"], "RECEIPT_JOURNAL_LIMIT");
    assert!(std::fs::read(&journal).unwrap() == before);
    *witness.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    let path = format!("/v1/transactions/{signature}");
    let (status, fill) = call(&api, &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(fill["state"], "FINALIZED");
    assert_eq!(fill["settlement"]["actualOutput"], "1000");
    check_witness(&fill, &url, &other);
    drop(api);
    let api = Api::new(config).unwrap();
    let history = page(&api, json!({"activeOnly":false})).await;
    assert!(history["items"] == json!([{"receipt":fill}]));
    for (node, sends) in [(&bank, 1), (&witness, 0)] {
        assert_eq!(
            node.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "sendTransaction")
                .count(),
            sends
        );
    }
    task.abort();
    witness_task.abort();
}

// Recreate pre-block journal entries from v3 terminal executions. Opening
// this copy checks both the v1 digests and the original signed intents.
fn paired_v1_copy(source: &Path, dest: &Path, expected: [&Value; 2]) {
    let mut converted = 0;
    copy_journal(source, dest, |receipt| {
        if receipt["witness"].get("block").is_some() {
            let original = expected
                .iter()
                .find(|r| r["signature"] == receipt["signature"])
                .unwrap();
            let proof = receipt["witness"].as_object_mut().unwrap();
            proof.remove("block");
            proof.insert(
                "observationHash".into(),
                original["legacyObservationHash"].clone(),
            );
            converted += 1;
        }
    });
    assert_eq!(converted, 2);
}

fn export_pair(name: &str, before: &Value, after: &Value) {
    if let Some(dir) = std::env::var_os("XONE_WITNESS_FIXTURE_DIR").filter(|d| !d.is_empty()) {
        for receipt in [before, after] {
            assert!(receipt.get("signedTransaction").is_none());
        }
        std::fs::create_dir_all(&dir).unwrap();
        let file = std::fs::File::create_new(Path::new(&dir).join(name)).unwrap();
        serde_json::to_writer(file, &json!({"before":before,"after":after})).unwrap();
    }
}

async fn rejected(api: &Api, path: &str, code: &str) {
    let (status, response) = call(api, path, Value::Null).await;
    assert!(!status.is_success());
    assert_eq!(response["error"], code);
}

pub(super) fn configured(
    bank: &Bank,
    urls: &[String],
    journal: &std::path::Path,
) -> (xone_config::ConfigSnapshot, xone_domain::Snapshot) {
    let (base, snapshot) = bank.api_with_rpc_sources(
        urls,
        Some(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/token2022.json"
        )),
        None,
    );
    let mut config = (*base.config).clone();
    drop(base);
    config.config.simulation.timeout_ms = 10_000;
    let c = &mut config.config.api;
    c.transaction_submission_enabled = true;
    c.transaction_submission_chains = vec![snapshot.reference.block.chain_key.clone()];
    c.transaction_max_pending = 2;
    c.transaction_receipt_journal = journal.to_str().unwrap().into();
    (config, snapshot)
}

// Drive the HTTP futures in this task, so dropping one cancels precisely that
// request. The one available execution permit belongs to the paused leader.
pub(super) async fn parked_submit<'a>(
    api: &'a Api,
    path: &'a str,
    payload: &Value,
    hold: Option<&super::concurrent::Hold>,
) -> impl std::future::Future<Output = (axum::http::StatusCode, Value)> + 'a {
    let mut request = Box::pin(call(api, path, payload.clone()));
    tokio::select! {
        biased;
        (status, _) = &mut request => panic!("submit completed before release: {status}"),
        _ = async {
            if let Some(hold) = hold {
                hold.wait().await;
            }
        } => {}
    }
    request
}

pub(super) fn count_rpc(bank: &Bank, method: &str) -> usize {
    bank.calls
        .lock()
        .unwrap()
        .iter()
        .filter(|name| name.as_str() == method)
        .count()
}

#[tokio::test]
async fn post_simulation_blockhash_faults_leave_no_intent_and_allow_retry() {
    let bank = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let dir = tempfile::tempdir().unwrap();
    let journal = dir.path().join("receipts.ndjson");
    let (config, snapshot) = configured(&bank, &[url], &journal);
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let (path, payload, signature) = signed_request(&api, &bank, "1000").await;
    for (mode, expected) in [
        ("post_simulation_regressed", "PREPARATION_STALE_RPC"),
        ("post_simulation_expired", "PREPARATION_BLOCKHASH_EXPIRED"),
        ("post_simulation_stale", "PREPARATION_STALE_RPC"),
        ("post_simulation_invalid", "PREPARATION_BLOCKHASH_EXPIRED"),
    ] {
        *bank.mode.lock().unwrap() = mode.into();
        let simulations = count_rpc(&bank, "simulateTransaction");
        let heights = count_rpc(&bank, "getBlockHeight");
        let (status, error) = call(&api, &path, payload.clone()).await;
        assert!(!status.is_success(), "{mode}");
        assert_eq!(error["error"], expected, "{mode}");
        assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 1);
        assert_eq!(count_rpc(&bank, "getBlockHeight"), heights + 2);
        assert_eq!(count_rpc(&bank, "sendTransaction"), 0);
        assert_eq!(std::fs::metadata(&journal).unwrap().len(), 0);
    }
    *bank.mode.lock().unwrap() = "ready".into();
    let (status, sent) = call(&api, &path, payload.clone()).await;
    assert_eq!(status, 200, "{}", sent["error"]);
    assert_eq!(sent["signature"], signature);
    assert_eq!(sent["state"], "SUBMITTED");
    assert_eq!(count_rpc(&bank, "sendTransaction"), 1);
    drop(api);

    let calls = bank.calls.lock().unwrap().len();
    let restarted = Api::new(config).unwrap();
    let (status, replay) = call(&restarted, &path, payload).await;
    assert_eq!(status, 200);
    assert_eq!(replay, sent);
    assert_eq!(bank.calls.lock().unwrap().len(), calls);
    task.abort();
}

#[tokio::test]
async fn failed_preflight_is_shared_and_abandoning_a_waiter_does_not_cancel_retry() {
    let (dir, bank, hold, api, task) = super::concurrent::setup("simulateTransaction").await;
    let (path, payload, signature) = signed_request(&api, &bank, "1000").await;
    let simulations = count_rpc(&bank, "simulateTransaction");
    *bank.mode.lock().unwrap() = "preflight_simulation_stale".into();
    hold.arm();
    let leader = parked_submit(&api, &path, &payload, Some(&hold)).await;
    let waiter = parked_submit(&api, &path, &payload, None).await;
    hold.release();
    let first = leader.await;
    let repeated = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
        .await
        .expect("waiter stranded by failed preflight");
    assert_eq!(first.1["error"], "PREPARATION_STALE_RPC");
    assert_eq!(repeated, first);
    assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 1);
    assert_eq!(count_rpc(&bank, "sendTransaction"), 0);
    let journal = dir.path().join("receipts.ndjson");
    assert_eq!(std::fs::metadata(journal).unwrap().len(), 0);

    *bank.mode.lock().unwrap() = "ready".into();
    hold.arm();
    let retry = parked_submit(&api, &path, &payload, Some(&hold)).await;
    drop(parked_submit(&api, &path, &payload, None).await);
    hold.release();
    let (status, receipt) = retry.await;
    assert_eq!(status, 200);
    assert_eq!(receipt["state"], "SUBMITTED");
    assert_eq!(receipt["signature"], signature);
    assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 2);
    assert_eq!(count_rpc(&bank, "sendTransaction"), 1);
    task.abort();
}

#[tokio::test]
async fn interrupted_submit_never_promotes_a_waiter_or_resends_a_durable_intent() {
    for method in ["simulateTransaction", "sendTransaction"] {
        let (dir, bank, hold, api, task) = super::concurrent::setup(method).await;
        let (path, payload, signature) = signed_request(&api, &bank, "1000").await;
        let simulations = count_rpc(&bank, "simulateTransaction");
        hold.arm();
        let leader = parked_submit(&api, &path, &payload, Some(&hold)).await;
        let waiter = parked_submit(&api, &path, &payload, None).await;
        drop(leader);
        hold.release();
        let (status, error) = tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter stranded by cancelled leader");
        assert_eq!(status, 422);
        assert_eq!(error["error"], "TRANSACTION_SUBMISSION_INTERRUPTED");
        assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 1);
        let sent = method == "sendTransaction";
        assert_eq!(count_rpc(&bank, "sendTransaction"), usize::from(sent));
        let journal = dir.path().join("receipts.ndjson");
        assert_eq!(std::fs::metadata(journal).unwrap().len() > 0, sent);
        if sent {
            // The Bank executed the transaction, but the Router never got
            // the acknowledgement. Only the durable reservation survives.
            let config = (*api.config).clone();
            drop(api);
            let restarted = Api::new(config).unwrap();
            let before = bank.calls.lock().unwrap().len();
            let (status, restored) = call(&restarted, &path, payload).await;
            assert_eq!(status, 200);
            assert_eq!(restored["state"], "SUBMITTING");
            assert_eq!(restored["signature"], signature);
            assert_eq!(bank.calls.lock().unwrap().len(), before);
            let lookup = format!("/v1/transactions/{}", signature.as_str().unwrap());
            let (status, settled) = call(&restarted, &lookup, Value::Null).await;
            assert_eq!(status, 200);
            assert_eq!(settled["state"], "FINALIZED");
            assert_eq!(settled["settlement"]["verified"], true);
            assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 1);
        } else {
            let (status, retry) = call(&api, &path, payload).await;
            assert_eq!(status, 200);
            assert_eq!(retry["state"], "SUBMITTED");
            assert_eq!(retry["signature"], signature);
            assert_eq!(count_rpc(&bank, "simulateTransaction"), simulations + 2);
        }
        assert_eq!(count_rpc(&bank, "sendTransaction"), 1);
        task.abort();
    }
}

fn check_expiry_requests(node: &Bank, signature: &Value, slot: u64) {
    let requests = node.requests.lock().unwrap();
    let review = &requests[requests.len() - 4..];
    assert_eq!(review[0]["method"], "getGenesisHash");
    assert_eq!(review[1]["method"], "getBlockHeight");
    assert_eq!(
        review[1]["params"],
        json!([{"commitment":"finalized","minContextSlot":slot}])
    );
    assert_eq!(review[2]["method"], "getSignatureStatuses");
    assert_eq!(
        review[2]["params"],
        json!([[signature],{"searchTransactionHistory":true}])
    );
    assert_eq!(review[3]["method"], "getTransaction");
    assert_eq!(review[3]["params"][0], *signature);
    assert_eq!(review[3]["params"][1]["commitment"], "finalized");
}

#[tokio::test]
async fn dual_expiry_releases_capacity_and_late_finality_recovers_after_restart() {
    let bank = Bank::token2022(1);
    let witness = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let (other, witness_task) = witness.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("receipts.ndjson");
    let (mut config, snapshot) = configured(&bank, &[url.clone(), other.clone()], &journal);
    config.config.api.transaction_max_pending = 1;
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let sent = submit(&api, &bank, "1000").await;
    let path = format!("/v1/transactions/{}", sent["signature"].as_str().unwrap());
    let slot = sent["feePreflight"]["minimumSendContextSlot"]
        .as_u64()
        .unwrap();
    bank.include_after_preparation();
    *witness.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    let pending = std::fs::read(&journal).unwrap();
    *bank.mode.lock().unwrap() = "expiry_primary".into();
    let unavailable = "RECEIPT_WITNESS_UNAVAILABLE";
    let mismatch = "RECEIPT_WITNESS_MISMATCH";
    for (mode, error) in [
        ("wrong_chain", mismatch),
        ("expiry_visible", mismatch),
        ("expiry_only_tx", mismatch),
        ("expiry_boundary", unavailable),
        ("expiry_stale", unavailable),
        ("expiry_unavailable", unavailable),
    ] {
        *witness.mode.lock().unwrap() = mode.into();
        rejected(&api, &path, error).await;
        assert!(std::fs::read(&journal).unwrap() == pending, "{mode}");
    }
    *witness.mode.lock().unwrap() = "expiry_witness".into();
    for (mode, error) in [
        ("expiry_boundary", unavailable),
        ("expiry_only_tx", mismatch),
    ] {
        *bank.mode.lock().unwrap() = mode.into();
        rejected(&api, &path, error).await;
        assert!(std::fs::read(&journal).unwrap() == pending, "{mode}");
    }
    assert_eq!(
        page(&api, json!({})).await["items"],
        json!([{"receipt":sent}])
    );
    *bank.mode.lock().unwrap() = "ready".into();
    *witness.mode.lock().unwrap() = "ready".into();
    let (submit_path, payload, signature) = signed_request(&api, &bank, "999").await;
    let (status, busy) = call(&api, &submit_path, payload.clone()).await;
    assert_eq!(status, 429);
    assert_eq!(busy["error"], "SUBMISSION_BUSY");

    *bank.mode.lock().unwrap() = "expiry_primary".into();
    *witness.mode.lock().unwrap() = "expiry_witness".into();
    for node in [&bank, &witness] {
        node.requests.lock().unwrap().clear();
    }
    let (status, expired) = call(&api, &path, Value::Null).await;
    assert_eq!(status, 200, "{}", expired["error"]);
    assert_eq!(expired["state"], "EXPIRED");
    assert_eq!(
        expired["error"],
        json!({
            "code":"SIGNATURE_NOT_OBSERVED","height":1_000_000_000u64,
            "expiryReview":{
                "primaryFingerprint":solana_rpc_fingerprint(&url),
                "witnessFingerprint":solana_rpc_fingerprint(&other),
                "lastValidBlockHeight":999_999_999u64,
                "primaryHeight":1_000_000_000u64,"witnessHeight":1_000_000_003u64,
                "primaryContextSlot":slot,"witnessContextSlot":slot+2
            }
        })
    );
    for node in [&bank, &witness] {
        check_expiry_requests(node, &sent["signature"], slot);
        *node.mode.lock().unwrap() = "expiry_later".into();
    }
    let sealed = std::fs::read(&journal).unwrap();
    *bank.mode.lock().unwrap() = "expiry_regressed".into();
    rejected(&api, &path, unavailable).await;
    assert!(std::fs::read(&journal).unwrap() == sealed);
    assert_eq!(
        page(&api, json!({})).await["items"],
        json!([{"receipt":expired}])
    );
    *bank.mode.lock().unwrap() = "expiry_later".into();
    let (status, refreshed) = call(&api, &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(refreshed, expired);
    assert!(std::fs::read(&journal).unwrap() == sealed);
    *bank.mode.lock().unwrap() = "ready".into();
    *witness.mode.lock().unwrap() = "ready".into();
    let (status, next) = call(&api, &submit_path, payload).await;
    assert_eq!(status, 200, "{}", next["error"]);
    assert_eq!(next["state"], "SUBMITTED");
    assert_eq!(next["signature"], signature);
    drop(api);

    let api = Api::new(config).unwrap();
    let (status, recovered) = call(&api, &path, Value::Null).await;
    assert_eq!(status, 200, "{}", recovered["error"]);
    assert_eq!(recovered["state"], "FINALIZED");
    assert_eq!(recovered["signature"], sent["signature"]);
    assert!(recovered["error"].is_null());
    assert_eq!(recovered["settlement"]["actualOutput"], "1000");
    check_witness(&recovered, &url, &other);
    for (node, sends) in [(&bank, 2), (&witness, 0)] {
        assert_eq!(
            node.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| *m == "sendTransaction")
                .count(),
            sends
        );
    }
    if let Some(dir) = std::env::var_os("XONE_EXPIRY_FIXTURE_DIR").filter(|d| !d.is_empty()) {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, receipt) in [("expired.json", &expired), ("recovered.json", &recovered)] {
            assert!(receipt.get("signedTransaction").is_none());
            let file = std::fs::File::create_new(Path::new(&dir).join(name)).unwrap();
            serde_json::to_writer(file, receipt).unwrap();
        }
    }
    task.abort();
    witness_task.abort();
}

#[tokio::test]
async fn finalized_block_review_precedes_any_signed_rpc_and_allows_a_clean_retry() {
    let bank = Bank::token2022(1);
    let witness = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let (other, witness_task) = witness.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("receipts.ndjson");
    let (config, snapshot) = configured(&bank, &[url, other], &journal);
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let (path, payload, signature) = signed_request(&api, &bank, "1000").await;
    for (node, mode, expected) in [
        (
            &bank,
            "conflicting_quote_block",
            "PREPARATION_BLOCK_CONFLICT",
        ),
        (
            &witness,
            "conflicting_quote_block",
            "PREPARATION_BLOCK_CONFLICT",
        ),
        (
            &witness,
            "missing_finalized_block",
            "PREPARATION_BLOCK_UNAVAILABLE",
        ),
        (&witness, "wrong_chain", "PREPARATION_WRONG_CHAIN"),
    ] {
        *node.mode.lock().unwrap() = mode.into();
        let (status, error) = call(&api, &path, payload.clone()).await;
        assert!(!status.is_success());
        assert_eq!(error["error"], expected, "{mode}");
        *node.mode.lock().unwrap() = "ready".into();
        assert_eq!(std::fs::metadata(&journal).unwrap().len(), 0);
        for rpc in [&bank, &witness] {
            assert!(rpc.transactions.lock().unwrap().is_empty());
            assert!(rpc.requests.lock().unwrap().iter().all(|request| {
                request["method"] != "sendTransaction"
                    && request["params"][0] != payload["signedTransaction"]
            }));
        }
    }
    let (status, sent) = call(&api, &path, payload.clone()).await;
    assert_eq!(status, 200, "{}", sent["error"]);
    assert!(sent["signature"] == signature);
    let calls = || {
        (
            bank.calls.lock().unwrap().len(),
            witness.calls.lock().unwrap().len(),
        )
    };
    let before = calls();
    let (status, replay) = call(&api, &path, payload).await;
    assert_eq!(status, 200);
    assert!(replay == sent);
    assert_eq!(calls(), before);
    assert_eq!(
        bank.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "sendTransaction")
            .count(),
        1
    );
    assert!(witness
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|m| matches!(m.as_str(), "getGenesisHash" | "getBlock")));
    task.abort();
    witness_task.abort();
}

#[tokio::test]
async fn removing_a_prepared_witness_cannot_downgrade_finality() {
    let bank = Bank::token2022(1);
    let witness = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let (other, witness_task) = witness.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("receipts.ndjson");
    let (mut config, snapshot) = configured(&bank, &[url.clone(), other.clone()], &journal);
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let sent = submit(&api, &bank, "1000").await;
    drop(api);
    let path = format!("/v1/transactions/{}", sent["signature"].as_str().unwrap());
    config.config.chains[1].rpc_urls.pop();
    let api = Api::new(config.clone()).unwrap();
    rejected(&api, &path, "RECEIPT_WITNESS_NOT_DISTINCT").await;
    assert_eq!(
        page(&api, json!({})).await["items"],
        json!([{"receipt":sent}])
    );
    drop(api);

    // Another healthy observer cannot replace the one that checked the
    // prepared blocks before submission, even with a byte-identical ledger.
    let replacement = Bank::token2022(1);
    *replacement.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    let (third, replacement_task) = replacement.serve().await;
    config.config.chains[1].rpc_urls.insert(0, third);
    let api = Api::new(config.clone()).unwrap();
    rejected(&api, &path, "RECEIPT_WITNESS_NOT_DISTINCT").await;
    assert!(replacement.calls.lock().unwrap().is_empty());
    drop(api);

    // Restore in reverse order. The preparation pins the original primary.
    *witness.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    config.config.chains[1].rpc_urls.insert(1, other.clone());
    let api = Api::new(config).unwrap();
    // Even matching RPCs cannot place a new fill in an already finalized Bank.
    let initial = std::fs::read(&journal).unwrap();
    rejected(&api, &path, "RECEIPT_WITNESS_MISMATCH").await;
    assert!(std::fs::read(&journal).unwrap() == initial);
    bank.include_after_preparation();
    witness.include_after_preparation();
    let (status, receipt) = call(&api, &path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(receipt["state"], "FINALIZED");
    check_witness(&receipt, &url, &other);
    assert!(replacement.calls.lock().unwrap().is_empty());
    replacement_task.abort();
    task.abort();
    witness_task.abort();
}

#[tokio::test]
async fn distinct_witness_required_for_finality_failure_and_legacy_reconciliation() {
    let bank = Bank::token2022(1);
    let witness = Bank::token2022(1);
    let (url, task) = bank.serve().await;
    let (other, witness_task) = witness.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("receipts.ndjson");
    let (mut config, snapshot) = configured(&bank, std::slice::from_ref(&url), &journal);
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let sent = submit(&api, &bank, "1000").await;
    *bank.mode.lock().unwrap() = "send_fail".into();
    let failed = submit(&api, &bank, "999").await;
    *bank.mode.lock().unwrap() = "ready".into();
    drop(api);
    bank.include_after_preparation();
    let v4_path = directory.path().join("schema-v4.ndjson");
    copy_journal(&journal, &v4_path, |r| {
        assert_eq!(r["schemaVersion"], 5);
        r["schemaVersion"] = json!(4);
        let fee = &mut r["feePreflight"];
        assert_eq!(fee["modelVersion"], "xone-solana-fee-preflight/2");
        fee["modelVersion"] = json!("xone-solana-fee-preflight/1");
        assert!(fee
            .as_object_mut()
            .unwrap()
            .remove("finalBlockhashValidity")
            .is_some());
        assert_eq!(fee["simulationObservedSlot"], fee["minimumSendContextSlot"]);
    });
    let mut v4_config = config.clone();
    v4_config.config.api.transaction_receipt_journal = v4_path.to_str().unwrap().into();
    let restored = Api::new(v4_config).unwrap();
    let v4_page = page(&restored, json!({})).await;
    assert_eq!(v4_page["items"].as_array().unwrap().len(), 2);
    for item in v4_page["items"].as_array().unwrap() {
        let fee = &item["receipt"]["feePreflight"];
        assert_eq!(fee["modelVersion"], "xone-solana-fee-preflight/1");
        assert!(fee.get("finalBlockhashValidity").is_none());
    }
    drop(restored);
    let v3_path = directory.path().join("schema-v3.ndjson");
    copy_journal(&v4_path, &v3_path, |r| {
        assert_eq!(r["schemaVersion"], 4);
        r["schemaVersion"] = json!(3);
        assert!(r["feePreflight"]["finalizedBlockReview"]
            .as_object_mut()
            .unwrap()
            .remove("accountBlock")
            .is_some());
    });
    let path = |r: &Value| format!("/v1/transactions/{}", r["signature"].as_str().unwrap());
    let success_path = path(&sent);
    let failure_path = path(&failed);
    let legacy_path = directory.path().join("legacy.ndjson");
    std::fs::copy(&journal, &legacy_path).unwrap();
    let mut legacy = config.clone();
    legacy.config.api.transaction_receipt_journal = legacy_path.to_str().unwrap().into();
    let api = Api::new(legacy.clone()).unwrap();
    let old = page(&api, json!({"refresh":true})).await;
    assert_eq!(old["items"].as_array().unwrap().len(), 2);
    for item in old["items"].as_array().unwrap() {
        assert!(matches!(
            item["receipt"]["state"].as_str(),
            Some("FINALIZED" | "FAILED")
        ));
        assert!(item["receipt"]["witness"].is_null());
    }
    drop(api);

    // A second path on the very same RPC is not a second observer.
    let initial = std::fs::read(&journal).unwrap();
    let mut alias = config.clone();
    alias.config.chains[1].rpc_urls.push(format!("{url}/alias"));
    let api = Api::new(alias).unwrap();
    rejected(&api, &success_path, "RECEIPT_WITNESS_NOT_DISTINCT").await;
    drop(api);
    config.config.chains[1].rpc_urls.push(other.clone());
    let api = Api::new(config.clone()).unwrap();
    let unavailable = "RECEIPT_WITNESS_UNAVAILABLE";
    let mismatch = "RECEIPT_WITNESS_MISMATCH";
    rejected(&api, &success_path, unavailable).await;
    *witness.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    // Both executions still settle the expected token amounts. Metadata
    // outside the settlement summary must independently agree as well.
    let signature = sent["signature"].as_str().unwrap();
    witness
        .transactions
        .lock()
        .unwrap()
        .get_mut(signature)
        .unwrap()["meta"]["logMessages"] = json!(["different program log"]);
    rejected(&api, &success_path, mismatch).await;
    *witness.transactions.lock().unwrap() = bank.transactions.lock().unwrap().clone();
    for (mode, code) in [
        ("wrong_chain", mismatch),
        ("submit_confirmed", unavailable),
        ("receipt_missing", unavailable),
        ("failure_slot", mismatch),
        ("failure_wire", mismatch),
        ("receipt_mismatch", mismatch),
    ] {
        *witness.mode.lock().unwrap() = mode.into();
        rejected(&api, &success_path, code).await;
    }
    for mode in [
        "failure_fee",
        "failure_other_native",
        "failure_token_amount",
    ] {
        *witness.mode.lock().unwrap() = mode.into();
        rejected(&api, &failure_path, mismatch).await;
    }
    // Changing even the order of two non-target signatures is a disagreement.
    // A missing block remains retryable for both successful and failed fills.
    for (mode, code) in [
        ("block_missing", unavailable),
        ("block_fork", mismatch),
        ("block_parent", mismatch),
        ("block_parent_slot", mismatch),
        ("settlement_gap", unavailable),
        ("settlement_fork", mismatch),
        ("block_order", mismatch),
    ] {
        *witness.mode.lock().unwrap() = mode.into();
        rejected(&api, &success_path, code).await;
        rejected(&api, &failure_path, code).await;
    }
    // Matching malformed responses must also fail independently of comparison.
    for mode in [
        "block_absent",
        "block_duplicate",
        "block_other_duplicate",
        "block_bad_signature",
        "block_bad_parent",
        "block_same_hash",
        "block_bad_hash",
        "settlement_cross",
        "settlement_fork",
    ] {
        *bank.mode.lock().unwrap() = mode.into();
        *witness.mode.lock().unwrap() = mode.into();
        rejected(&api, &success_path, mismatch).await;
        if mode.starts_with("settlement_") {
            rejected(&api, &failure_path, mismatch).await;
        }
    }
    *bank.mode.lock().unwrap() = "ready".into();
    assert!(std::fs::read(&journal).unwrap() == initial);
    // Isolate one conflicting failure while the matching fill finalizes.
    *witness.mode.lock().unwrap() = "failure_meta_success".into();
    let mixed = page(&api, json!({"refresh":true})).await;
    let items = mixed["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let conflict = items
        .iter()
        .find(|i| i["receipt"]["signature"] == failed["signature"])
        .unwrap();
    assert_eq!(conflict["error"], mismatch);
    assert_eq!(conflict["receipt"], failed);
    let success = &items
        .iter()
        .find(|i| i["receipt"]["signature"] == sent["signature"])
        .unwrap()["receipt"];
    assert_eq!(success["state"], "FINALIZED");
    assert_eq!(success["settlement"]["actualOutput"], "1000");
    check_witness(success, &url, &other);
    *witness.mode.lock().unwrap() = "ready".into();
    let (status, failure) = call(&api, &failure_path, Value::Null).await;
    assert_eq!(status, 200);
    assert_eq!(failure["state"], "FAILED");
    assert_eq!(failure["failureFee"]["networkFeeNative"], "5000");
    assert_eq!(failure["failureFee"]["observedTokenRollbackMatched"], true);
    assert_eq!(failure["failureFee"]["observedNativeRollbackMatched"], true);
    check_witness(&failure, &url, &other);
    let first = &success["witness"]["block"];
    let second = &failure["witness"]["block"];
    assert_eq!(first["signatureCount"], 4);
    assert_eq!(second["signatureCount"], 4);
    assert_eq!(first["signaturesHash"], second["signaturesHash"]);
    let mut positions = [first, second].map(|b| b["signatureIndex"].as_u64().unwrap());
    positions.sort();
    assert_eq!(positions, [1, 2]);
    drop(api);

    legacy.config.chains[1].rpc_urls.push(other.clone());
    let api = Api::new(legacy.clone()).unwrap();
    *witness.mode.lock().unwrap() = "wrong_chain".into();
    rejected(&api, &success_path, mismatch).await;
    assert_eq!(page(&api, json!({"activeOnly":false})).await, old);
    *witness.mode.lock().unwrap() = "ready".into();
    let upgraded = page(&api, json!({"activeOnly":false,"refresh":true})).await;
    assert_eq!(upgraded["items"].as_array().unwrap().len(), 2);
    for item in upgraded["items"].as_array().unwrap() {
        let receipt = &item["receipt"];
        let expected = if receipt["state"] == "FAILED" {
            &failure
        } else {
            success
        };
        assert_eq!(receipt["signature"], expected["signature"]);
        assert_eq!(receipt["witness"], expected["witness"]);
    }
    drop(api);
    let calls = || {
        (
            bank.calls.lock().unwrap().len(),
            witness.calls.lock().unwrap().len(),
        )
    };
    let paired_path = directory.path().join("paired-v1.ndjson");
    // Replay from the submitted state so v3 hashes never depend on the current identity.
    let mut v3 = config.clone();
    v3.config.api.transaction_receipt_journal = v3_path.to_str().unwrap().into();
    let api = Api::new(v3).unwrap();
    let (status, v3_success) = call(&api, &success_path, Value::Null).await;
    assert_eq!(status, 200);
    let (status, v3_failure) = call(&api, &failure_path, Value::Null).await;
    assert_eq!(status, 200);
    drop(api);
    for r in [&v3_success, &v3_failure] {
        assert!(r["witness"]["block"].is_object());
        assert!(r["witness"]["block"].get("ancestry").is_none());
    }
    let current_records = [success, &failure];
    let success = &v3_success;
    let failure = v3_failure;
    paired_v1_copy(&v3_path, &paired_path, [success, &failure]);
    let mut paired = config.clone();
    paired.config.api.transaction_receipt_journal = paired_path.to_str().unwrap().into();
    let initial = std::fs::read(&paired_path).unwrap();
    let before = calls();
    let verify = |r: &Value| format!("{}?verifyBlock=true", path(r));
    let mut removed = paired.clone();
    removed.config.chains[1].rpc_urls.pop();
    let api = Api::new(removed).unwrap();
    rejected(&api, &verify(success), "RECEIPT_WITNESS_NOT_DISTINCT").await;
    drop(api);
    let mut removed = paired.clone();
    removed.config.chains[1].rpc_urls.remove(0);
    let api = Api::new(removed).unwrap();
    rejected(&api, &verify(&failure), mismatch).await;
    drop(api);
    assert!(std::fs::read(&paired_path).unwrap() == initial);
    paired.config.chains[1].rpc_urls.reverse();
    let api = Api::new(paired.clone()).unwrap();
    let (status, old_success) = call(&api, &success_path, Value::Null).await;
    assert_eq!(status, 200);
    let (status, old_failure) = call(&api, &failure_path, Value::Null).await;
    assert_eq!(status, 200);
    for old in [&old_success, &old_failure] {
        assert!(old["witness"].get("block").is_none());
        assert!(old.get("legacyObservationHash").is_none());
    }
    page(&api, json!({"activeOnly":false,"refresh":true})).await;
    assert_eq!(calls(), before);
    *witness.mode.lock().unwrap() = "block_fork".into();
    rejected(&api, &verify(success), mismatch).await;
    *witness.mode.lock().unwrap() = "block_missing".into();
    rejected(&api, &verify(&failure), unavailable).await;
    assert!(std::fs::read(&paired_path).unwrap() == initial);
    *witness.mode.lock().unwrap() = "ready".into();
    for (old, expected, name) in [
        (&old_success, success, "success.json"),
        (&old_failure, &failure, "failure.json"),
    ] {
        let (status, current) = call(&api, &verify(expected), Value::Null).await;
        assert_eq!(status, 200);
        assert_eq!(current["witness"], expected["witness"]);
        assert_eq!(
            current["legacyObservationHash"],
            old["witness"]["observationHash"]
        );
        assert_eq!(current["settlement"], old["settlement"]);
        assert_eq!(current["failureFee"], old["failureFee"]);
        export_pair(name, old, &current);
    }
    drop(api);
    let before = calls();
    let sealed = std::fs::read(&paired_path).unwrap();
    for (restart, records) in [
        (config, current_records),
        (legacy, current_records),
        (paired, [success, &failure]),
    ] {
        let api = Api::new(restart).unwrap();
        for expected in records {
            let (status, restored) = call(&api, &path(expected), Value::Null).await;
            assert_eq!(status, 200);
            assert_eq!(restored["witness"], expected["witness"]);
            assert_eq!(restored["state"], expected["state"]);
            let (status, repeat) = call(&api, &verify(expected), Value::Null).await;
            assert_eq!(status, 200);
            assert_eq!(repeat, restored);
        }
        assert_eq!(page(&api, json!({})).await["items"], json!([]));
    }
    assert_eq!(before, calls());
    assert!(std::fs::read(&paired_path).unwrap() == sealed);
    assert_eq!(
        bank.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| *m == "sendTransaction")
            .count(),
        2
    );
    assert!(witness.calls.lock().unwrap().iter().all(|m| matches!(
        m.as_str(),
        "getGenesisHash" | "getSignatureStatuses" | "getTransaction" | "getBlock"
    )));
    task.abort();
    witness_task.abort();
}
