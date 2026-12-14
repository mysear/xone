//! Two independent local VM executions of the same signed atomic message.
//! Only the primary receives sendTransaction. Both use the same initial bank.
use super::{call, make_pair, number, same_bank, wallet_worker, Bank};
use crate::signed_simulation;
use serde_json::{json, Value};
use xone_execution_preparation::solana_rpc_fingerprint;
use xone_quote_api::Api;

async fn submit_pair(split: bool, exact_out: bool) {
    let (mut bank, second, mut request) = make_pair(split, exact_out);
    request["verification"] = "VERIFIED".into();
    let (base, snapshot, rpc, owner) = same_bank(&mut bank, Some(second), 1).await;
    let observer = Bank {
        data: bank.data.clone(),
        mode: bank.mode.clone(),
        calls: Default::default(),
        requests: Default::default(),
        transactions: Default::default(),
    };
    let (secondary, witness) = observer.serve().await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = (*base.config).clone();
    drop(base);
    let chain = config
        .config
        .chains
        .iter_mut()
        .find(|chain| chain.key == snapshot.reference.block.chain_key)
        .unwrap();
    let primary = chain.rpc_urls[0].clone();
    chain.rpc_urls.push(secondary.clone());
    let options = &mut config.config.api;
    options.transaction_submission_enabled = true;
    options.transaction_submission_chains = vec![chain.key.clone()];
    options.transaction_max_pending = 2;
    options.transaction_receipt_journal =
        directory.path().join("receipts").to_str().unwrap().into();
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let endpoint = if exact_out {
        "/v1/quote-exact-out"
    } else {
        "/v1/quote"
    };
    let quote = call(&api, endpoint, request).await;
    assert_eq!(quote["verification"]["level"], "VERIFIED");
    let selected = &quote["quality"]["costRanking"]["selectedExecution"];
    let prefix = format!("/v1/quotes/{}", quote["quoteId"].as_str().unwrap());
    let prepared = call(&api, &format!("{prefix}/prepare"), json!({})).await;
    assert_eq!(prepared["ready"], true);
    assert_eq!(
        prepared["quoteVerificationEvidenceId"],
        xone_domain::hash(selected).unwrap()
    );
    assert_eq!(
        prepared["routePathEnds"],
        if split { json!([1, 2]) } else { json!([2]) }
    );
    assert_eq!(prepared["routeLegs"], selected["routeLegs"]);
    assert_eq!(prepared["priorityFeeLamports"], "1");
    assert_eq!(prepared["feeLamports"], "5001");
    let legs = prepared["routeLegs"].as_array().unwrap();
    assert_eq!(legs.len(), 2);
    assert_ne!(legs[0]["poolId"], legs[1]["poolId"]);
    let prefix = format!(
        "{prefix}/preparations/{}",
        prepared["preparationHash"].as_str().unwrap()
    );
    let path = format!("{prefix}/simulate-independent");
    let evidence = call(&api, &path, Value::Null).await;
    let signed = wallet_worker(
        &bank,
        "sign",
        prepared["unsignedTransaction"].as_str().unwrap(),
        "ready",
    )
    .await;
    let wire = signed["signedTransaction"].as_str().unwrap();
    let signed_evidence = call(&api, &path, json!({"signedTransaction":wire})).await;
    for replay in [&evidence, &signed_evidence] {
        assert_eq!(replay["routeLegs"], prepared["routeLegs"]);
        assert_eq!(replay["routePathEnds"], prepared["routePathEnds"]);
        assert_eq!(replay["routeIntermediateBalancesReconciled"], true);
        assert_eq!(replay["actualInput"], quote["consumedIn"]);
        assert_eq!(replay["actualOutput"], quote["grossBuyAmount"]);
        assert_eq!(replay["feeLamports"], prepared["feeLamports"]);
    }
    assert_eq!(signed_evidence["signed"], true);
    assert_eq!(
        signed_evidence["postAccountsHash"],
        evidence["postAccountsHash"]
    );
    let payload =
        json!({"signedTransaction":wire,"evidenceHash":evidence["evidenceHash"],"confirm":true});
    let submit = format!("{prefix}/submit");
    let sent = call(&api, &submit, payload.clone()).await;
    assert_eq!(sent["state"], "SUBMITTED");
    assert!(sent["signature"] == signed["signature"]);
    signed_simulation::check(&sent, &evidence);
    drop(api);

    let signature = signed["signature"].as_str().unwrap();
    let tx = wallet_worker(&observer, "execute", wire, "ready").await;
    assert!(tx["signature"] == signed["signature"] && tx["meta"]["err"].is_null());
    assert_eq!(tx["meta"]["fee"], 5001);
    observer
        .transactions
        .lock()
        .unwrap()
        .insert(signature.to_owned(), tx);
    bank.include_after_preparation();
    observer.include_after_preparation();
    let api = Api::new(config.clone()).unwrap();
    assert!(call(&api, &submit, payload).await == sent);
    let path = format!("/v1/transactions/{signature}");
    let receipt = call(&api, &path, Value::Null).await;
    assert_eq!(receipt["state"], "FINALIZED");
    assert_eq!(
        receipt["witness"]["block"]["ancestry"],
        crate::execution_bank::expected_ancestry(&prepared)
    );
    assert!(receipt["feePreflight"] == sent["feePreflight"]);
    assert_eq!(
        receipt["witness"]["primaryFingerprint"],
        solana_rpc_fingerprint(&primary)
    );
    assert_eq!(
        receipt["witness"]["witnessFingerprint"],
        solana_rpc_fingerprint(&secondary)
    );
    let fill = &receipt["settlement"];
    assert_eq!(fill["verified"], true);
    assert_eq!(fill["actualInput"], quote["consumedIn"]);
    assert_eq!(fill["actualOutput"], quote["grossBuyAmount"]);
    assert_eq!(fill["payerLamportDelta"], "-5001");
    assert_eq!(fill["feeLamports"], "5001");
    assert_eq!(fill["actualPersistentRentLamports"], "0");
    if split {
        assert!(fill.get("intermediateAccounts").is_none());
        assert_eq!(
            number(fill, "actualInput"),
            number(&legs[0], "input") + number(&legs[1], "input")
        );
        assert_eq!(
            number(fill, "actualOutput"),
            number(&legs[0], "output") + number(&legs[1], "output")
        );
    } else {
        assert_eq!(legs[1]["sourceInitialTokenBalance"], "7");
        assert_eq!(legs[1]["input"], legs[0]["output"]);
        let accounts = fill["intermediateAccounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["address"], legs[1]["sourceTokenAccount"]);
        assert_eq!(accounts[0]["creditedTokenAmount"], "0");
        assert_eq!(accounts[0]["rentDepositNative"], "0");
    }
    drop(api);
    let calls = || {
        (
            bank.calls.lock().unwrap().len(),
            observer.calls.lock().unwrap().len(),
        )
    };
    let before = calls();
    let restored = Api::new(config).unwrap();
    assert!(call(&restored, &path, Value::Null).await == receipt);
    assert_eq!(calls(), before);
    for (node, sends) in [(&bank, 1), (&observer, 0)] {
        assert_eq!(
            node.calls
                .lock()
                .unwrap()
                .iter()
                .filter(|m| m.as_str() == "sendTransaction")
                .count(),
            sends
        );
    }
    for task in [rpc, owner, witness] {
        task.abort();
        let _ = task.await;
    }
}

#[tokio::test]
async fn atomic_two_hop_signed_submission_and_recovery() {
    for exact_out in [false, true] {
        submit_pair(false, exact_out).await;
    }
}

#[tokio::test]
async fn atomic_split_signed_submission_and_recovery() {
    for exact_out in [false, true] {
        submit_pair(true, exact_out).await;
    }
}
