//! A v2 send intent binds the signed SBF execution and RPC preflight.
//! V3 also binds the finalized headers and sources reviewed before submission.
//! Recovery verifies the commitments without replaying the RPCs.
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

// Use the same bounded path when re-reading RPC headers and opening the journal.
pub(crate) fn finalized_headers(prepared: &Value) -> Result<Vec<&Value>> {
    let conflict = || err("PREPARATION_BLOCK_CONFLICT");
    let blocks = &prepared["finalizedBlocks"];
    let quote = &blocks["quote"];
    let accounts = &blocks["accounts"];
    let snapshot = &prepared["snapshotRef"]["block"];
    if quote["slot"] != snapshot["number_or_slot"]
        || quote["blockhash"] != snapshot["hash"]
        || quote["previousBlockhash"] != snapshot["parent_hash"]
        || quote["timestampMs"] != snapshot["timestamp_ms"]
        || accounts["slot"] != prepared["observedSlot"]
        || accounts["slot"] != prepared["costs"]["accountObservedSlot"]
    {
        return Err(conflict());
    }
    let mut path = vec![quote];
    match blocks["relationship"].as_str() {
        Some("SAME_SLOT") if quote == accounts => {}
        Some("DIRECT_PARENT") => path.push(accounts),
        Some("VERIFIED_ANCESTRY") => {
            let middle = blocks["intermediates"]
                .as_array()
                .filter(|a| !a.is_empty())
                .ok_or_else(conflict)?;
            if middle.len() > 31 {
                return Err(err("PREPARATION_ANCESTRY_LIMIT"));
            }
            path.extend(middle);
            path.push(accounts);
        }
        _ => return Err(conflict()),
    }
    if blocks
        .as_object()
        .is_none_or(|b| b.len() != if path.len() > 2 { 4 } else { 3 })
    {
        return Err(conflict());
    }
    let anchor = quote["previousBlockhash"]
        .as_str()
        .filter(|s| super::valid_blockhash(s))
        .ok_or_else(conflict)?;
    let mut seen = std::collections::BTreeSet::from([anchor]);
    for (index, block) in path.iter().enumerate() {
        let slot = block["slot"].as_u64().ok_or_else(conflict)?;
        let parent = block["parentSlot"].as_u64().ok_or_else(conflict)?;
        let hash = block["blockhash"]
            .as_str()
            .filter(|s| super::valid_blockhash(s))
            .ok_or_else(conflict)?;
        if block.as_object().is_none_or(|b| b.len() != 5)
            || parent >= slot
            || !seen.insert(hash)
            || block["timestampMs"]
                .as_u64()
                .is_none_or(|ms| ms % 1000 != 0)
            || (index > 0
                && (path[index - 1]["slot"] != parent
                    || path[index - 1]["blockhash"] != block["previousBlockhash"]))
        {
            return Err(conflict());
        }
    }
    Ok(path)
}

fn validate_review(prepared: &Value, review: &Value) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    finalized_headers(prepared).map_err(|_| corrupt())?;
    let primary = review["primaryFingerprint"]
        .as_str()
        .filter(|s| digest(s))
        .ok_or_else(corrupt)?;
    let witness = review.get("witnessFingerprint").ok_or_else(corrupt)?;
    if review.as_object().is_none_or(|fields| fields.len() != 3)
        || review["blocksHash"] != hash(&prepared["finalizedBlocks"])?
        || (!witness.is_null() && (!witness.as_str().is_some_and(digest) || witness == primary))
        || prepared.get("rpcSourceSelection").is_some_and(|source| {
            source["policy"] != "ONE_ENDPOINT_PER_ATTEMPT"
                || source["selectedSourceFingerprint"] != primary
                || source["configuredSources"].as_u64().is_none_or(|n| n < 2)
                || witness.is_null()
        })
    {
        return Err(corrupt());
    }
    Ok(())
}

pub(super) fn validate(receipt: &Receipt) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    let prepared = &receipt.preparation;
    let fee = receipt.fee_preflight.as_ref().ok_or_else(corrupt)?;
    if receipt.schema_version == 3 {
        if prepared["snapshotRef"]["block"]["chain_key"] != receipt.context.chain_key {
            return Err(corrupt());
        }
        validate_review(prepared, &fee["finalizedBlockReview"])?;
    }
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

    fn reviewed_intent() -> Receipt {
        let mut r = intent();
        r.schema_version = 3;
        let primary = "a".repeat(64);
        let first = bs58::encode([1u8; 32]).into_string();
        let prior = bs58::encode([2u8; 32]).into_string();
        let header = json!({"slot":45,"parentSlot":42,"timestampMs":1000,"blockhash":first,"previousBlockhash":prior});
        let p = &mut r.preparation;
        p["snapshotRef"] = json!({"block":{"number_or_slot":45,"timestamp_ms":1000,"hash":first,"parent_hash":prior,"chain_key":r.context.chain_key}});
        p["observedSlot"] = json!(45);
        p["costs"] = json!({"accountObservedSlot":45});
        p["finalizedBlocks"] = json!({"quote":header,"accounts":header,"relationship":"SAME_SLOT"});
        p["rpcSourceSelection"] = json!({"configuredSources":2,"selectedSourceFingerprint":primary,"policy":"ONE_ENDPOINT_PER_ATTEMPT"});
        p.as_object_mut().unwrap().remove("preparationHash");
        p["preparationHash"] = json!(hash(p).unwrap());
        let fee = r.fee_preflight.as_mut().unwrap();
        fee["preparationHash"] = p["preparationHash"].clone();
        fee["finalizedBlockReview"] = json!({"primaryFingerprint":primary,"witnessFingerprint":"b".repeat(64),"blocksHash":hash(&p["finalizedBlocks"]).unwrap()});
        let execution = &mut fee["signedSimulation"];
        execution["preparationHash"] = p["preparationHash"].clone();
        execution.as_object_mut().unwrap().remove("bindingHash");
        execution["bindingHash"] = json!(hash(execution).unwrap());
        r
    }

    #[test]
    fn reviewed_intent_pins_both_sources_on_restart_and_settlement() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let original = reviewed_intent();
        let mut journal = Journal::open(&path, 2).unwrap();
        journal.reserve(original.clone()).unwrap();
        drop(journal);
        let mut journal = Journal::open(&path, 2).unwrap();
        assert_eq!(journal.get(&original.signature), Some(original.clone()));
        let mut terminal = original.clone();
        terminal.state = crate::execution_receipts::State::Finalized;
        terminal.slot = Some(48);
        terminal.confirmation_status = Some("finalized".into());
        terminal.settlement =
            Some(json!({"verified":true,"transactionSha256":terminal.transaction_sha256}));
        assert!(journal.update(terminal.clone()).is_err());
        assert!(terminal
            .witness_for(&"a".repeat(64), &"c".repeat(64))
            .is_err());
        assert!(terminal
            .witness_for(&"a".repeat(64), &"b".repeat(64))
            .is_ok());
        drop(journal);
        let bytes = std::fs::read(&path).unwrap();
        for (key, value) in [
            ("primaryFingerprint", json!("c".repeat(64))),
            ("witnessFingerprint", json!("a".repeat(64))),
            ("witnessFingerprint", Value::Null),
            ("blocksHash", json!("c".repeat(64))),
            ("extra", json!(true)),
            ("strip", Value::Null),
            ("version", Value::Null),
        ] {
            let mut entry: Entry<Receipt> = serde_json::from_slice(&bytes).unwrap();
            let fee = entry.receipt.fee_preflight.as_mut().unwrap();
            match key {
                "strip" => {
                    fee.as_object_mut().unwrap().remove("finalizedBlockReview");
                }
                "version" => entry.receipt.schema_version = 2,
                _ => fee["finalizedBlockReview"][key] = value,
            }
            entry.entry_hash =
                hash(&json!([entry.sequence, entry.previous_hash, entry.receipt])).unwrap();
            let mut encoded = serde_json::to_vec(&entry).unwrap();
            encoded.push(b'\n');
            std::fs::write(&path, encoded).unwrap();
            assert!(Journal::open(&path, 2).is_err(), "{key}");
        }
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
