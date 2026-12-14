use serde_json::Value;
use xone_domain::hash;

// Compare the public, durable summary against the original unsigned execution.
// Never include a signed wire or a wallet signature in assertion diagnostics.
pub fn check(receipt: &Value, unsigned: &Value) {
    let fee = &receipt["feePreflight"];
    assert_eq!(fee["modelVersion"], "xone-solana-fee-preflight/2");
    let first = &fee["blockhashValidity"];
    let last = &fee["finalBlockhashValidity"];
    assert_eq!(last["minimumContextSlot"], fee["simulationObservedSlot"]);
    assert_eq!(last["observedSlot"], fee["minimumSendContextSlot"]);
    assert_eq!(last["recentBlockhash"], first["recentBlockhash"]);
    assert_eq!(last["lastValidBlockHeight"], first["lastValidBlockHeight"]);
    let height = last["blockHeight"].as_u64().unwrap();
    assert!(height >= first["blockHeight"].as_u64().unwrap());
    assert!(height <= last["lastValidBlockHeight"].as_u64().unwrap());
    assert!(last["observedSlot"].as_u64().unwrap() >= last["minimumContextSlot"].as_u64().unwrap());
    let simulation = &fee["signedSimulation"];
    assert_eq!(simulation["modelVersion"], "xone-solana-signed-sbf/1");
    assert_eq!(simulation["signed"], true);
    assert_eq!(simulation["submitted"], false);
    assert_eq!(simulation["independentProductionVerification"], false);
    assert!(simulation.get("signedTransaction").is_none());
    assert!(simulation["signature"] == receipt["signature"]);
    assert_eq!(
        simulation["transactionSha256"],
        receipt["transactionSha256"]
    );
    assert_eq!(simulation["messageSha256"], fee["feeMessageSha256"]);
    assert_eq!(simulation["preparationHash"], receipt["preparationHash"]);
    assert_eq!(simulation["unsignedEvidenceHash"], unsigned["evidenceHash"]);
    assert_ne!(simulation["signedEvidenceHash"], unsigned["evidenceHash"]);
    assert_eq!(simulation["signedEvidenceHash"].as_str().unwrap().len(), 64);
    for key in [
        "bankSha256",
        "runtimeManifestSha256",
        "workerSha256",
        "postAccountsHash",
        "accountSource",
        "actualInput",
        "actualOutput",
        "feeLamports",
        "unitsConsumed",
    ] {
        assert!(!unsigned[key].is_null(), "{key}");
        assert_eq!(simulation[key], unsigned[key], "{key}");
    }
    let mut body = simulation.clone();
    let binding = body.as_object_mut().unwrap().remove("bindingHash").unwrap();
    assert_eq!(binding, hash(&body).unwrap());
}
