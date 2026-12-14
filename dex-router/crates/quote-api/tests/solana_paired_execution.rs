//! First-wave Solana protocols, controlled original SBFs and two loopback
//! readbacks. The observer executes a fresh local VM, never a second send.
#[path = "support/execution_bank.rs"]
mod execution_bank;
#[path = "support/signed_simulation.rs"]
mod signed_simulation;

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use execution_bank::{wallet_worker, Bank, AUTH};
use serde_json::{json, Value};
use tower::ServiceExt;
use xone_execution_preparation::solana_rpc_fingerprint;
use xone_quote_api::Api;

async fn call(api: &Api, path: &str, body: Value) -> Value {
    let request = if path.starts_with("/v1/transactions/") {
        Request::get(path)
    } else {
        Request::post(path)
    };
    let response = api
        .handler()
        .oneshot(
            request
                .header("authorization", format!("Bearer {AUTH}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    assert_eq!(status, StatusCode::OK, "{}", value["error"]);
    value
}

async fn execute(
    load: fn(usize) -> Bank,
    index: usize,
    protocol: &str,
    forward: bool,
    exact_out: bool,
) {
    let bank = load(index);
    let witness = load(index);
    let pool = &bank.data["pool"];
    assert_eq!(pool["protocol"], protocol);
    assert_eq!(bank.data["zeroForOne"], forward);
    assert_eq!(bank.data["exactOut"], exact_out);
    let (sell, buy) = if forward {
        ("token0", "token1")
    } else {
        ("token1", "token0")
    };
    let mut request = bank.request();
    assert_eq!(request["sellToken"], pool[sell]);
    assert_eq!(request["buyToken"], pool[buy]);
    let endpoint = if exact_out {
        "/v1/quote-exact-out"
    } else {
        request["kind"] = "EXACT_IN".into();
        request.as_object_mut().unwrap().remove("buyAmount");
        request.as_object_mut().unwrap().remove("maxSellAmount");
        request["sellAmount"] = bank.data["sellAmount"].clone();
        "/v1/quote"
    };

    let (primary, primary_task) = bank.serve().await;
    let (secondary, witness_task) = witness.serve().await;
    let (base, snapshot) = bank.api_with_rpc_sources(
        &[primary.clone(), secondary.clone()],
        Some(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/sbf-runtime/rpc-capture.json"
        )),
        None,
    );
    let mut config = (*base.config).clone();
    drop(base);
    let directory = tempfile::tempdir().unwrap();
    config.config.simulation.timeout_ms = 10_000;
    let c = &mut config.config.api;
    c.transaction_submission_enabled = true;
    c.transaction_submission_chains = vec![snapshot.reference.block.chain_key.clone()];
    c.transaction_max_pending = 2;
    c.transaction_receipt_journal = directory.path().join("receipts").to_str().unwrap().into();
    let api = Api::new(config.clone()).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let q = call(&api, endpoint, request).await;
    assert_eq!(q["kind"], if exact_out { "EXACT_OUT" } else { "EXACT_IN" });
    assert_eq!(q["consumedIn"], bank.data["requiredInput"]);
    assert_eq!(q["grossBuyAmount"], bank.data["actualOutput"]);
    let prefix = format!("/v1/quotes/{}", q["quoteId"].as_str().unwrap());
    let mut options = bank.data["preparationOptions"].clone();
    options["simulate"] = true.into();
    let prepared = call(&api, &format!("{prefix}/prepare"), options).await;
    assert_eq!(prepared["ready"], true);
    assert_eq!(prepared["rpcSourceSelection"]["configuredSources"], 2);
    assert_eq!(
        prepared["rpcSourceSelection"]["selectedSourceFingerprint"],
        solana_rpc_fingerprint(&primary)
    );
    let prefix = format!(
        "{prefix}/preparations/{}",
        prepared["preparationHash"].as_str().unwrap()
    );
    let evidence = call(&api, &format!("{prefix}/simulate-independent"), Value::Null).await;
    assert_eq!(evidence["sourceBankUnchanged"], true);
    for result in [&prepared["simulation"], &evidence] {
        assert_eq!(result["actualInput"], q["consumedIn"]);
        assert_eq!(result["actualOutput"], q["grossBuyAmount"]);
    }
    let signed = wallet_worker(
        &bank,
        "sign",
        prepared["unsignedTransaction"].as_str().unwrap(),
        "ready",
    )
    .await;
    // Independently request a signed SBF replay. Only the live blockhash
    // observation and outer digest are excluded from its durable commitment.
    let mut replay = call(
        &api,
        &format!("{prefix}/simulate-independent"),
        json!({"signedTransaction":signed["signedTransaction"]}),
    )
    .await;
    assert_eq!(replay["signed"], true);
    assert!(replay["walletSignature"] == signed["signature"]);
    let fields = replay.as_object_mut().unwrap();
    assert!(fields.remove("blockhashValidity").is_some());
    assert!(fields.remove("evidenceHash").is_some());
    let expected_digest = xone_domain::hash(&replay).unwrap();
    assert!(bank.transactions.lock().unwrap().is_empty());
    let payload = json!({"signedTransaction":signed["signedTransaction"],"evidenceHash":evidence["evidenceHash"],"confirm":true});
    let sent = call(&api, &format!("{prefix}/submit"), payload.clone()).await;
    assert_eq!(sent["state"], "SUBMITTED");
    assert!(sent["signature"] == signed["signature"]);
    assert_eq!(
        sent["feePreflight"]["finalizedBlockReview"],
        json!({
            "primaryFingerprint":solana_rpc_fingerprint(&primary),
            "witnessFingerprint":solana_rpc_fingerprint(&secondary),
            "accountBlock":{"slot":prepared["observedSlot"],"blockhash":prepared["finalizedBlocks"]["accounts"]["blockhash"]},
            "blocksHash":xone_domain::hash(&prepared["finalizedBlocks"]).unwrap()
        })
    );
    assert_eq!(
        &*witness.calls.lock().unwrap(),
        &["getGenesisHash", "getBlock"]
    );
    for (node, expected_reads) in [(&bank, 2), (&witness, 1)] {
        let requests = node.requests.lock().unwrap();
        let reviews = requests
            .iter()
            .filter(|r| r["method"] == "getBlock" && r["params"][1]["transactionDetails"] == "none")
            .collect::<Vec<_>>();
        // The primary already read the same block during preparation.
        assert_eq!(reviews.len(), expected_reads);
        for review in reviews {
            assert_eq!(review["params"][0], prepared["observedSlot"]);
            assert_eq!(review["params"][1]["commitment"], "finalized");
        }
    }
    signed_simulation::check(&sent, &evidence);
    let proof = &sent["feePreflight"]["signedSimulation"];
    assert_eq!(proof["signedEvidenceHash"], expected_digest);
    assert_eq!(proof["transactionSha256"], replay["transactionSha256"]);
    assert_eq!(proof["messageSha256"], replay["messageSha256"]);
    let calls = bank.calls.lock().unwrap().len();
    let duplicate = call(&api, &format!("{prefix}/submit"), payload).await;
    assert!(duplicate == sent);
    assert_eq!(bank.calls.lock().unwrap().len(), calls);
    assert_eq!(witness.calls.lock().unwrap().len(), 2);
    drop(api);
    let tx = wallet_worker(
        &witness,
        "execute",
        signed["signedTransaction"].as_str().unwrap(),
        "ready",
    )
    .await;
    assert!(tx["signature"] == signed["signature"]);
    assert_eq!(tx["meta"]["err"], Value::Null);
    assert_eq!(tx["meta"]["fee"], 5000);
    let signature = signed["signature"].as_str().unwrap();
    witness
        .transactions
        .lock()
        .unwrap()
        .insert(signature.into(), tx);
    bank.include_after_preparation();
    witness.include_after_preparation();
    let path = format!("/v1/transactions/{signature}");
    let api = Api::new(config.clone()).unwrap();
    let receipt = call(&api, &path, Value::Null).await;
    assert_eq!(receipt["state"], "FINALIZED");
    assert_eq!(receipt["confirmationStatus"], "finalized");
    assert_eq!(receipt["sellToken"], pool[sell]);
    assert_eq!(receipt["buyToken"], pool[buy]);
    assert_eq!(receipt["caller"], bank.data["caller"]);
    assert_eq!(receipt["recipient"], bank.data["recipient"]);
    assert_eq!(receipt["quoteId"], q["quoteId"]);
    assert_eq!(receipt["evidenceHash"], evidence["evidenceHash"]);
    assert!(receipt["feePreflight"] == sent["feePreflight"]);
    let fill = &receipt["settlement"];
    assert_eq!(fill["verified"], true);
    assert_eq!(fill["actualInput"], q["consumedIn"]);
    assert_eq!(fill["actualOutput"], q["grossBuyAmount"]);
    assert_eq!(fill["feeLamports"], "5000");
    assert_eq!(
        fill["payerLamportDelta"],
        prepared["expectedPayerLamportDelta"]
    );
    let proof = &receipt["witness"];
    assert_eq!(
        proof["primaryFingerprint"],
        solana_rpc_fingerprint(&primary)
    );
    assert_eq!(
        proof["witnessFingerprint"],
        solana_rpc_fingerprint(&secondary)
    );
    assert_eq!(proof["slot"], receipt["slot"]);
    assert_eq!(proof["observationHash"].as_str().unwrap().len(), 64);
    let signatures = [
        bs58::encode([7; 64]).into_string(),
        signature.to_owned(),
        bs58::encode([8; 64]).into_string(),
    ];
    assert_eq!(
        proof["block"],
        json!({
            "blockhash":bs58::encode([9; 32]).into_string(),
            "previousBlockhash":bs58::encode([10; 32]).into_string(),
            "parentSlot":receipt["slot"].as_u64().unwrap()-2,
            "ancestry":execution_bank::expected_ancestry(&prepared),
            "signatureIndex":1,
            "signatureCount":3,
            "signaturesHash":xone_domain::hash(&signatures).unwrap()
        })
    );
    for source in [&bank, &witness] {
        let requests = source.requests.lock().unwrap();
        let slots: Vec<_> = requests
            .iter()
            .filter(|r| {
                r["method"] == "getBlock" && r["params"][1]["transactionDetails"] == "signatures"
            })
            .map(|r| &r["params"][0])
            .collect();
        assert_eq!(slots, [&receipt["slot"]]);
        let anchor = prepared["observedSlot"].as_u64().unwrap();
        let intermediates = requests
            .iter()
            .filter(|r| r["method"] == "getBlock" && r["params"][1]["transactionDetails"] == "none")
            .map(|r| r["params"][0].as_u64().unwrap())
            .filter(|n| *n != anchor)
            .collect::<Vec<_>>();
        assert_eq!(intermediates, [anchor + 4, anchor + 2]);
    }
    drop(api);
    let trace = || {
        (
            bank.calls.lock().unwrap().len(),
            witness.calls.lock().unwrap().len(),
        )
    };
    let before = trace();
    let restored = Api::new(config).unwrap();
    assert!(call(&restored, &path, Value::Null).await == receipt);
    assert_eq!(trace(), before);
    assert_eq!(
        bank.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.as_str() == "sendTransaction")
            .count(),
        1
    );
    assert_eq!(
        &*witness.calls.lock().unwrap(),
        &[
            "getGenesisHash",
            "getBlock",
            "getGenesisHash",
            "getSignatureStatuses",
            "getTransaction",
            "getBlock",
            "getBlock",
            "getBlock"
        ]
    );
    if let Some(dir) = std::env::var_os("XONE_PRESEND_FIXTURE_DIR").filter(|d| !d.is_empty()) {
        let direction = if forward { "forward" } else { "reverse" };
        let kind = if exact_out { "exact-out" } else { "exact-in" };
        let file = format!("{protocol}-{direction}-{kind}.json");
        std::fs::create_dir_all(&dir).unwrap();
        let sample = json!({"quote":q,"prepared":prepared,"receipt":receipt});
        let encoded = sample.to_string();
        assert!(!encoded.contains(signed["signedTransaction"].as_str().unwrap()));
        assert!(!encoded.contains(&primary) && !encoded.contains(&secondary));
        let file = std::fs::File::create_new(std::path::Path::new(&dir).join(file)).unwrap();
        serde_json::to_writer(file, &sample).unwrap();
    }
    primary_task.abort();
    witness_task.abort();
    eprintln!(
        "{protocol} {sell}->{buy} {} paid={} received={} fee={} witness={}",
        q["kind"],
        fill["actualInput"],
        fill["actualOutput"],
        fill["feeLamports"],
        proof["observationHash"]
    );
}

#[tokio::test]
async fn paired_signed_settlements_cover_first_wave_in_both_directions() {
    // The four indices per protocol are forward out/in, then reverse out/in.
    for (load, protocol, indices) in [
        (
            Bank::raydium_funding as fn(usize) -> Bank,
            "raydium-cpmm-creator",
            [0, 3, 2, 5],
        ),
        (Bank::rayclmm, "raydium-clmm-static", [14, 15, 16, 17]),
        (Bank::orca, "orca-whirlpools-static", [4, 5, 6, 7]),
    ] {
        for (position, index) in indices.into_iter().enumerate() {
            execute(load, index, protocol, position < 2, position % 2 == 0).await;
        }
    }
}
