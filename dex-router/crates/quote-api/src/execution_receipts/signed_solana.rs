//! A v2 send intent must bind the signed SBF execution and RPC preflight
//! to the same prepared transaction. Recovery does not replay either call.
use super::{lfj::digest, Receipt};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::Value;
use xone_domain::{err, hash, Result};
use xone_execution_plan::solana_signed::verify;

fn bound(value: &Value, field: &str) -> Result<bool> {
    let Some(mut body) = value.as_object().cloned() else {
        return Ok(false);
    };
    let commitment = body.remove(field);
    Ok(commitment.as_ref().and_then(Value::as_str) == Some(hash(&body)?.as_str()))
}

pub(super) fn validate(receipt: &Receipt) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    let prepared = &receipt.preparation;
    let fee = receipt.fee_preflight.as_ref().ok_or_else(corrupt)?;
    let execution = &fee["signedSimulation"];
    if !bound(prepared, "preparationHash")?
        || !bound(execution, "bindingHash")?
        || prepared["quoteId"] != receipt.quote_id
        || fee["modelVersion"] != "xone-solana-fee-preflight/1"
        || fee["chainKey"] != receipt.context.chain_key
        || fee["genesisHash"] != receipt.genesis_hash
        || fee["preparationHash"] != prepared["preparationHash"]
        || fee["networkFeeNative"] != prepared["feeLamports"]
        || fee["transactionSha256"] != receipt.transaction_sha256
    {
        return Err(corrupt());
    }

    let unsigned = prepared["unsignedTransaction"]
        .as_str()
        .filter(|s| s.len() <= 1644)
        .ok_or_else(corrupt)?;
    let unsigned = STANDARD.decode(unsigned).map_err(|_| corrupt())?;
    let raw = STANDARD
        .decode(&receipt.signed_transaction)
        .map_err(|_| corrupt())?;
    let info = verify(&unsigned, &raw, &receipt.context.caller).map_err(|_| corrupt())?;
    if info.signature != receipt.signature
        || info.transaction_sha256 != receipt.transaction_sha256
        || fee["feeMessageSha256"] != info.message_sha256
        || prepared["messageBase64"] != STANDARD.encode(&raw[65..])
        || execution["modelVersion"] != "xone-solana-signed-sbf/1"
        // Every field of the v1 summary is checked below. Do not expose
        // unrecognized journal data (especially a raw wire) in public receipts.
        || execution.as_object().is_none_or(|fields| fields.len() != 20)
        || execution["signature"] != info.signature
        || execution["transactionSha256"] != info.transaction_sha256
        || execution["messageSha256"] != info.message_sha256
        || execution["preparationHash"] != prepared["preparationHash"]
        || execution["unsignedEvidenceHash"] != receipt.evidence_hash
        || execution["signed"] != true
        || execution["submitted"] != false
        || execution["independentProductionVerification"] != false
        || !matches!(
            execution["accountSource"].as_str(),
            Some("PREPARATION_RPC_CAPTURE" | "PINNED_LOCAL_BANK")
        )
        || execution["unitsConsumed"].as_u64().is_none()
        || ![
            "unsignedEvidenceHash",
            "signedEvidenceHash",
            "bankSha256",
            "runtimeManifestSha256",
            "workerSha256",
            "postAccountsHash",
        ]
        .iter()
        .all(|k| execution[*k].as_str().is_some_and(digest))
    {
        return Err(corrupt());
    }
    for (actual, expected) in [
        ("actualInput", "quotedInput"),
        ("actualOutput", "quotedOutput"),
        ("feeLamports", "feeLamports"),
    ] {
        if execution[actual] != prepared[expected]
            || !execution[actual]
                .as_str()
                .is_some_and(|s| s.parse::<u64>().is_ok_and(|n| n.to_string() == s))
        {
            return Err(corrupt());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution_receipts::{tests::receipt, Entry, Journal};
    use ring::signature::{Ed25519KeyPair, KeyPair};
    use serde_json::json;

    fn intent() -> Receipt {
        let key = Ed25519KeyPair::from_seed_unchecked(&[7; 32]).unwrap();
        let mut r = receipt();
        r.schema_version = 2;
        r.context.caller = bs58::encode(key.public_key().as_ref()).into_string();
        r.evidence_hash = "b".repeat(64);
        let mut raw = vec![0u8; 65];
        raw[0] = 1;
        raw.extend_from_slice(&[1, 0, 0, 1]);
        raw.extend_from_slice(key.public_key().as_ref());
        raw.extend_from_slice(&[0; 33]);
        let unsigned = raw.clone();
        let signature = key.sign(&raw[65..]);
        raw[1..65].copy_from_slice(signature.as_ref());
        let info = verify(&unsigned, &raw, &r.context.caller).unwrap();
        r.signed_transaction = STANDARD.encode(&raw);
        r.signature = info.signature;
        r.transaction_sha256 = info.transaction_sha256;
        let mut p = json!({
            "quoteId":r.quote_id,"unsignedTransaction":STANDARD.encode(unsigned),
            "messageBase64":STANDARD.encode(&raw[65..]),"quotedInput":"10",
            "quotedOutput":"20","feeLamports":"5000"
        });
        p["preparationHash"] = hash(&p).unwrap().into();
        let mut execution = json!({
            "modelVersion":"xone-solana-signed-sbf/1","signature":r.signature,
            "transactionSha256":r.transaction_sha256,"messageSha256":info.message_sha256,
            "preparationHash":p["preparationHash"],"unsignedEvidenceHash":r.evidence_hash,
            "signedEvidenceHash":"c".repeat(64),"bankSha256":"d".repeat(64),
            "runtimeManifestSha256":"e".repeat(64),"workerSha256":"f".repeat(64),
            "postAccountsHash":"a".repeat(64),"accountSource":"PREPARATION_RPC_CAPTURE",
            "actualInput":"10","actualOutput":"20","feeLamports":"5000","unitsConsumed":25000,
            "signed":true,"submitted":false,"independentProductionVerification":false
        });
        execution["bindingHash"] = hash(&execution).unwrap().into();
        r.fee_preflight = Some(json!({
            "modelVersion":"xone-solana-fee-preflight/1","chainKey":r.context.chain_key,
            "genesisHash":r.genesis_hash,"preparationHash":p["preparationHash"],
            "networkFeeNative":"5000","transactionSha256":r.transaction_sha256,
            "feeMessageSha256":info.message_sha256,"signedSimulation":execution
        }));
        r.preparation = p;
        r
    }

    #[test]
    fn signed_sbf_intent_survives_restart_and_rejects_rehashed_substitutions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let original = intent();
        let mut journal = Journal::open(&path, 2).unwrap();
        assert!(journal.reserve(original.clone()).unwrap().1);
        let mut duplicate = original.clone();
        duplicate.evidence_hash = "c".repeat(64);
        assert_eq!(
            journal.reserve(duplicate).unwrap_err().0,
            "INDEPENDENT_SIMULATION_REQUIRED"
        );
        drop(journal);
        let journal = Journal::open(&path, 2).unwrap();
        assert!(journal.get(&original.signature).as_ref() == Some(&original));
        drop(journal);

        let bytes = std::fs::read(&path).unwrap();
        for (key, replacement) in [
            ("actualInput", json!("11")),
            ("actualOutput", json!("19")),
            ("feeLamports", json!("4999")),
            ("messageSha256", json!("0".repeat(64))),
            ("unsignedEvidenceHash", json!("1".repeat(64))),
            ("transactionSha256", json!("2".repeat(64))),
            ("unexpected", json!("extra")),
            ("submitted", json!(true)),
            ("independentProductionVerification", json!(true)),
        ] {
            let mut entry: Entry<Receipt> = serde_json::from_slice(&bytes).unwrap();
            let replay = &mut entry.receipt.fee_preflight.as_mut().unwrap()["signedSimulation"];
            replay[key] = replacement;
            replay.as_object_mut().unwrap().remove("bindingHash");
            replay["bindingHash"] = hash(replay).unwrap().into();
            entry.entry_hash =
                hash(&json!([entry.sequence, entry.previous_hash, entry.receipt])).unwrap();
            let mut wire = serde_json::to_vec(&entry).unwrap();
            wire.push(b'\n');
            std::fs::write(&path, wire).unwrap();
            assert!(Journal::open(&path, 2).is_err(), "{key}");
        }
    }

    #[test]
    fn signed_sbf_cannot_be_stripped_or_carried_by_legacy_intents() {
        let mut r = intent();
        r.schema_version = 1;
        let dir = tempfile::tempdir().unwrap();
        let mut journal = Journal::open(&dir.path().join("journal"), 2).unwrap();
        assert!(journal.reserve(r.clone()).is_err());
        r.schema_version = 2;
        let mut changed = r.clone();
        changed.signed_transaction = STANDARD.encode([1u8; 134]);
        assert!(journal.reserve(changed).is_err());
        let witness = r.fee_preflight.as_mut().unwrap();
        witness.as_object_mut().unwrap().remove("signedSimulation");
        assert!(journal.reserve(r).is_err());
    }
}
