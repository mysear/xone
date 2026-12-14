//! A v2 send intent binds the signed SBF execution and RPC preflight.
//! V3 also binds the finalized headers and sources reviewed before submission.
//! V4 links a paired settlement back to the reviewed account block.
//! V5 requires a second blockhash observation after signed RPC simulation.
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

// Each row describes a parent, starting at the prepared account block.
// The inclusion block is already stored alongside the ordered signature proof.
pub(super) fn validate_ancestry(prepared: &Value, block: &Value) -> Result<()> {
    let invalid = || err("RECEIPT_WITNESS_INVALID");
    let path = block["ancestry"]
        .as_array()
        .filter(|rows| (1..=super::MAX_SETTLEMENT_LINKS).contains(&rows.len()))
        .ok_or_else(invalid)?;
    let accounts = &prepared["finalizedBlocks"]["accounts"];
    for key in ["slot", "blockhash", "parentSlot", "previousBlockhash"] {
        if path[0][key] != accounts[key] {
            return Err(invalid());
        }
    }
    // Reject a return to any earlier hash, including the preparation path.
    let headers = finalized_headers(prepared).map_err(|_| invalid())?;
    let mut seen = std::collections::BTreeSet::new();
    for header in headers {
        seen.insert(header["previousBlockhash"].as_str().ok_or_else(invalid)?);
    }
    if !seen.insert(block["blockhash"].as_str().ok_or_else(invalid)?) {
        return Err(invalid());
    }
    for (index, parent) in path.iter().enumerate() {
        let child = path.get(index + 1).unwrap_or(block);
        let slot = parent["slot"].as_u64().ok_or_else(invalid)?;
        let hash = parent["blockhash"]
            .as_str()
            .filter(|s| super::valid_blockhash(s))
            .ok_or_else(invalid)?;
        if parent.as_object().is_none_or(|fields| fields.len() != 4)
            || !seen.insert(hash)
            || parent["parentSlot"].as_u64().ok_or_else(invalid)? >= slot
            || child["parentSlot"] != slot
            || child["previousBlockhash"] != hash
        {
            return Err(invalid());
        }
    }
    Ok(())
}

fn validate_review(prepared: &Value, review: &Value, linked: bool) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    finalized_headers(prepared).map_err(|_| corrupt())?;
    let primary = review["primaryFingerprint"]
        .as_str()
        .filter(|s| digest(s))
        .ok_or_else(corrupt)?;
    let witness = review.get("witnessFingerprint").ok_or_else(corrupt)?;
    let accounts = &prepared["finalizedBlocks"]["accounts"];
    if review
        .as_object()
        .is_none_or(|fields| fields.len() != if linked { 4 } else { 3 })
        || (linked
            && review["accountBlock"]
                != serde_json::json!({"slot":accounts["slot"], "blockhash":accounts["blockhash"]}))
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

fn validate_send_window(prepared: &Value, fee: &Value, raw: &[u8], accounts: usize) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    let initial = &fee["blockhashValidity"];
    let last = &fee["finalBlockhashValidity"];
    let read = |v: &Value| v.as_u64().ok_or_else(corrupt);
    let minimum =
        crate::transaction_lifecycle::minimum_preflight_slot(prepared).map_err(|_| corrupt())?;
    let expiry = read(&prepared["lastValidBlockHeight"])?;
    // verify() already checked this legacy single-signature message. Its
    // 1232-byte limit always puts the account count in one compact byte.
    let offset = 65 + 3 + 1 + accounts * 32;
    let recent = bs58::encode(raw.get(offset..offset + 32).ok_or_else(corrupt)?).into_string();
    if prepared["recentBlockhash"] != recent
        || fee["preparationMinimumContextSlot"] != minimum
        || initial["minimumContextSlot"] != minimum
        || last["minimumContextSlot"] != fee["simulationObservedSlot"]
        || last["observedSlot"] != fee["minimumSendContextSlot"]
        || read(&last["blockHeight"])? < read(&initial["blockHeight"])?
        || read(&last["blockHeight"])? > expiry
        || ![
            minimum,
            read(&initial["observedSlot"])?,
            read(&fee["feeObservedSlot"])?,
            read(&fee["accountObservedSlot"])?,
            read(&fee["simulationObservedSlot"])?,
            read(&last["observedSlot"])?,
        ]
        .is_sorted()
    {
        return Err(corrupt());
    }
    for observation in [initial, last] {
        if observation.as_object().is_none_or(|obj| obj.len() != 6)
            || observation["authority"] != "CONFIRMED_RPC_OBSERVATION"
            || observation["recentBlockhash"] != recent
            || observation["lastValidBlockHeight"] != expiry
        {
            return Err(corrupt());
        }
    }
    Ok(())
}

pub(super) fn validate(receipt: &Receipt) -> Result<()> {
    let corrupt = || err("RECEIPT_JOURNAL_CORRUPT");
    let prepared = &receipt.preparation;
    let fee = receipt.fee_preflight.as_ref().ok_or_else(corrupt)?;
    if receipt.schema_version >= 3 {
        if prepared["snapshotRef"]["block"]["chain_key"] != receipt.context.chain_key {
            return Err(corrupt());
        }
        validate_review(
            prepared,
            &fee["finalizedBlockReview"],
            receipt.schema_version >= 4,
        )?;
    }
    let model = if receipt.schema_version == 5 {
        "xone-solana-fee-preflight/2"
    } else {
        if fee.get("finalBlockhashValidity").is_some() {
            return Err(corrupt());
        }
        "xone-solana-fee-preflight/1"
    };
    let execution = &fee["signedSimulation"];
    if !bound(prepared, "preparationHash")?
        || !bound(execution, "bindingHash")?
        || prepared["quoteId"] != receipt.quote_id
        || fee["modelVersion"] != model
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
    if receipt.schema_version == 5 {
        validate_send_window(prepared, fee, &raw, info.account_keys.len())?;
    }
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

    fn send_intent() -> Receipt {
        let mut r = reviewed_intent();
        r.schema_version = 5;
        let p = &mut r.preparation;
        let recent = bs58::encode([0u8; 32]).into_string();
        p["recentBlockhash"] = json!(recent);
        p["lastValidBlockHeight"] = json!(40);
        p["costs"] = json!({"accountObservedSlot":45,"networkFeeNative":"5000",
            "modelVersion":"xone-solana-native-cost/1","status":"MESSAGE_BOUND_RPC_ESTIMATE",
            "feeMinimumContextSlot":45,"feeObservedSlot":46});
        p.as_object_mut().unwrap().remove("preparationHash");
        p["preparationHash"] = hash(p).unwrap().into();
        let fee = r.fee_preflight.as_mut().unwrap();
        fee["modelVersion"] = json!("xone-solana-fee-preflight/2");
        fee["preparationHash"] = p["preparationHash"].clone();
        fee["finalizedBlockReview"]["accountBlock"] = json!({"slot":45,
            "blockhash":p["finalizedBlocks"]["accounts"]["blockhash"]});
        let observation = |minimum, observed, height| {
            json!({"authority":"CONFIRMED_RPC_OBSERVATION",
            "minimumContextSlot":minimum,"observedSlot":observed,"blockHeight":height,
            "recentBlockhash": recent,"lastValidBlockHeight":40})
        };
        fee["preparationMinimumContextSlot"] = json!(46);
        fee["blockhashValidity"] = observation(46, 47, 39);
        fee["feeObservedSlot"] = json!(48);
        fee["accountObservedSlot"] = json!(49);
        fee["simulationObservedSlot"] = json!(50);
        fee["finalBlockhashValidity"] = observation(50, 51, 40);
        fee["minimumSendContextSlot"] = json!(51);
        let s = &mut fee["signedSimulation"];
        s["preparationHash"] = p["preparationHash"].clone();
        s.as_object_mut().unwrap().remove("bindingHash");
        s["bindingHash"] = hash(s).unwrap().into();
        r
    }

    #[test]
    fn send_window_rejects_inconsistent_observations() {
        let original = send_intent();
        validate(&original).unwrap();
        for (path, value) in [
            ("/minimumSendContextSlot", json!(50)),
            ("/accountObservedSlot", json!(51)),
            ("/feeObservedSlot", json!(46)),
            ("/blockhashValidity/minimumContextSlot", json!(45)),
            ("/blockhashValidity/blockHeight", json!(41)),
            ("/finalBlockhashValidity/minimumContextSlot", json!(49)),
            ("/finalBlockhashValidity/recentBlockhash", json!("wrong")),
            ("/finalBlockhashValidity/lastValidBlockHeight", json!(41)),
            ("/finalBlockhashValidity/blockHeight", json!(41)),
            ("/finalBlockhashValidity", Value::Null),
            ("/modelVersion", json!("xone-solana-fee-preflight/1")),
        ] {
            let mut bad = original.clone();
            *bad.fee_preflight
                .as_mut()
                .unwrap()
                .pointer_mut(path)
                .unwrap() = value;
            assert!(validate(&bad).is_err(), "{path}");
        }
    }

    #[test]
    fn paired_intent_cannot_rewind_dispatch_or_seal_a_single_source_mismatch() {
        use crate::execution_receipts::State;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let mut journal = Journal::open(&path, 1).unwrap();
        let intent = send_intent();
        journal.reserve(intent.clone()).unwrap();
        let mut submitted = intent.clone();
        submitted.state = State::Submitted;
        let mut unknown = intent.clone();
        unknown.state = State::Unknown;
        unknown.error = Some(json!({"code":"TRANSACTION_RPC_UNAVAILABLE"}));
        journal.validate(&unknown).unwrap();
        journal.update(submitted.clone()).unwrap();
        for rewind in [intent.clone(), submitted, unknown] {
            assert_eq!(
                journal.update(rewind).unwrap_err().0,
                "RECEIPT_TRANSITION_INVALID"
            );
        }
        let mut mismatch = intent.clone();
        mismatch.state = State::SettlementMismatch;
        mismatch.slot = Some(51);
        mismatch.confirmation_status = Some("finalized".into());
        mismatch.error = Some(json!({"code":"RECEIPT_AMOUNT_MISMATCH"}));
        assert_eq!(
            journal.update(mismatch.clone()).unwrap_err().0,
            "RECEIPT_WITNESS_INVALID"
        );
        journal.append(&mismatch).unwrap();
        drop(journal);
        assert_eq!(
            Journal::open(&path, 1).err().unwrap().0,
            "RECEIPT_WITNESS_INVALID"
        );
    }

    #[test]
    fn post_fsync_guard_persists_skip_across_restart_and_later_observations() {
        use crate::execution_receipts::State;
        for (reason, current) in [("QUOTE_EXPIRED", true), ("QUOTE_STATE_CHANGED", false)] {
            let mut intent = send_intent();
            if !current {
                intent.context.deadline_ms = u64::MAX;
            }
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("journal");
            let mut journal = Journal::open(&path, 1).unwrap();
            let (mut skipped, send) = journal
                .reserve_for_send(intent.clone(), || {
                    assert!(std::fs::metadata(&path).unwrap().len() > 0);
                    current
                })
                .unwrap();
            assert!(!send);
            assert_eq!(skipped.state, State::Unknown);
            assert_eq!(skipped.public()["localSendSkipped"], reason);
            assert_eq!(skipped.public()["sendAttempted"], false);
            assert_eq!(skipped.public()["error"]["reason"], reason);
            drop(journal);
            let mut journal = Journal::open(&path, 1).unwrap();
            assert_eq!(
                journal.reserve_for_send(intent, || panic!()).unwrap(),
                (skipped.clone(), false)
            );
            skipped.error = Some(json!({"code":"SIGNATURE_NOT_OBSERVED","height":39}));
            journal.update(skipped.clone()).unwrap();
            skipped.local_send_skipped = None;
            assert!(journal.update(skipped.clone()).is_err());
            drop(journal);
            let restored = Journal::open(&path, 1)
                .unwrap()
                .get(&skipped.signature)
                .unwrap();
            assert_eq!(restored.public()["sendAttempted"], false);
            assert_eq!(restored.public()["localSendSkipped"], reason);
        }
    }

    #[test]
    fn linked_settlement_checks_every_parent_and_bounds_the_extra_journal_space() {
        use crate::execution_receipts::{State, MAX_ENTRY_BYTES, MAX_SETTLEMENT_LINKS};
        let mut original = reviewed_intent();
        original.schema_version = 4;
        let mut anchor = original.preparation["finalizedBlocks"]["accounts"].clone();
        anchor.as_object_mut().unwrap().remove("timestampMs");
        let review = &mut original.fee_preflight.as_mut().unwrap()["finalizedBlockReview"];
        review["accountBlock"] = json!({"slot":anchor["slot"],"blockhash":anchor["blockhash"]});
        let mut changed = original.clone();
        changed.fee_preflight.as_mut().unwrap()["finalizedBlockReview"]["accountBlock"]["slot"] =
            json!(44);
        assert!(validate(&changed).is_err());
        let mut legacy = original.clone();
        legacy.schema_version = 3;
        assert!(validate(&legacy).is_err());

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("journal");
        let mut journal = Journal::open(&path, 2).unwrap();
        journal.reserve(original.clone()).unwrap();
        let mut terminal = original;
        terminal.state = State::Finalized;
        terminal.confirmation_status = Some("finalized".into());
        terminal.settlement = Some(
            json!({"verified":true,"transactionSha256":terminal.transaction_sha256,
            "padding":"x".repeat(48 * 1024)}),
        );
        let key = |n| bs58::encode([n; 32]).into_string();
        let mut ancestry = vec![anchor];
        for i in 1..MAX_SETTLEMENT_LINKS {
            let slot = 45 + 2 * i;
            ancestry.push(
                json!({"slot":slot,"blockhash":key(u8::try_from(i+2).unwrap()),
                "parentSlot":slot-2,"previousBlockhash":ancestry[i-1]["blockhash"]}),
            );
        }
        let last = ancestry.last().unwrap();
        terminal.slot = Some(last["slot"].as_u64().unwrap() + 2);
        let block = json!({"blockhash":key(200),"parentSlot":last["slot"],"previousBlockhash":last["blockhash"],
            "signatureCount":1,"signatureIndex":0,"signaturesHash":"a".repeat(64),"ancestry":ancestry});
        let (primary, secondary) = ("a".repeat(64), "b".repeat(64));
        for (ptr, value) in [
            ("/ancestry", json!([])),
            ("/ancestry/0/parentSlot", json!(40)),
            ("/ancestry/1/previousBlockhash", json!(key(5))),
            ("/ancestry/2/parentSlot", json!(46)),
            ("/parentSlot", json!(45)),
            ("/blockhash", json!(key(3))),
        ] {
            let mut bad = block.clone();
            *bad.pointer_mut(ptr).unwrap() = value;
            assert!(terminal
                .block_witness_for(&primary, &secondary, &bad)
                .is_err());
        }
        let mut too_long = block.clone();
        too_long["ancestry"]
            .as_array_mut()
            .unwrap()
            .push(json!({"slot":terminal.slot,"blockhash":block["blockhash"],
            "parentSlot":block["parentSlot"],"previousBlockhash":block["previousBlockhash"]}));
        too_long["blockhash"] = json!(key(201));
        too_long["parentSlot"] = json!(terminal.slot);
        too_long["previousBlockhash"] = block["blockhash"].clone();
        assert!(validate_ancestry(&terminal.preparation, &too_long).is_err());
        let mut stripped = block.clone();
        stripped.as_object_mut().unwrap().remove("ancestry");
        assert!(terminal
            .block_witness_for(&primary, &secondary, &stripped)
            .is_err());
        terminal.witness = Some(terminal.witness_for(&primary, &secondary).unwrap());
        assert!(journal.update(terminal.clone()).is_err());
        terminal.witness = Some(
            terminal
                .block_witness_for(&primary, &secondary, &block)
                .unwrap(),
        );
        let mut oversized = terminal.clone();
        oversized.settlement.as_mut().unwrap()["padding"] = json!("x".repeat(MAX_ENTRY_BYTES));
        oversized.witness = Some(
            oversized
                .block_witness_for(&primary, &secondary, &block)
                .unwrap(),
        );
        assert_eq!(
            journal.update(oversized).unwrap_err().0,
            "RECEIPT_JOURNAL_LIMIT"
        );
        journal.update(terminal.clone()).unwrap();
        drop(journal);
        let mut bytes = std::fs::read(&path).unwrap();
        let start = bytes.iter().position(|b| *b == b'\n').unwrap() + 1;
        assert!(bytes.len() - start > MAX_ENTRY_BYTES);
        assert!(Journal::open(&path, 2).unwrap().get(&terminal.signature) == Some(terminal));
        // Whitespace is not part of the canonical hash and must not buy capacity.
        bytes.pop();
        bytes.extend_from_slice(&vec![b' '; 18 * 1024]);
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();
        assert!(matches!(Journal::open(&path,2),Err(e) if e.0=="RECEIPT_JOURNAL_LIMIT"));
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
