//! Check the persisted failure projection against the original signed intent.
//! The transaction and metadata hashes identify RPC inputs, not stored payloads.
use super::{lfj::digest, Receipt, State};
use crate::failure_fees::{instruction_failure, projection, required_accounts};
use base64::{engine::general_purpose::STANDARD, Engine};
use xone_domain::{err, Result};

pub(super) fn validate(r: &Receipt) -> Result<()> {
    let invalid = || err("RECEIPT_JOURNAL_CORRUPT");
    let Some(error) = r
        .error
        .as_ref()
        .filter(|e| e["code"] == "ONCHAIN_TRANSACTION_FAILED")
    else {
        return if r.state == State::Failed || r.failure_fee.is_some() {
            Err(invalid())
        } else {
            Ok(())
        };
    };
    let detail = &error["detail"];
    let verification = error.get("feeVerificationError");
    if detail.is_null()
        || error.as_object().map(|o| o.len()) != Some(2 + usize::from(verification.is_some()))
        || r.settlement.is_some()
        || r.slot.is_none()
    {
        return Err(invalid());
    }
    let status = r.confirmation_status.as_deref().ok_or_else(invalid)?;
    let Some(fee) = &r.failure_fee else {
        return match (&r.state, status, verification) {
            (State::ReceiptPending, "processed", None) => Ok(()),
            (State::ReceiptPending, "confirmed" | "finalized", Some(code))
                if code == "RECEIPT_META_MISSING" =>
            {
                Ok(())
            }
            (State::SettlementMismatch, "confirmed" | "finalized", Some(code))
                if matches!(
                    code.as_str(),
                    Some(
                        "SIGNED_TRANSACTION_INVALID"
                            | "RECEIPT_WIRE_MISMATCH"
                            | "RECEIPT_SLOT_MISMATCH"
                            | "RECEIPT_FAILURE_STATUS_MISMATCH"
                            | "RECEIPT_FAILURE_UNSUPPORTED"
                            | "RECEIPT_FEE_INVALID"
                            | "RECEIPT_BALANCE_INVALID"
                            | "RECEIPT_FAILURE_BALANCE_MISMATCH"
                            | "RECEIPT_META_INVALID"
                            | "RECEIPT_TOKEN_IDENTITY"
                            | "RECEIPT_FAILURE_TOKEN_MISMATCH"
                    )
                ) =>
            {
                Ok(())
            }
            _ => Err(invalid()),
        };
    };
    let instructions = r.preparation["instructions"]
        .as_array()
        .ok_or_else(invalid)?;
    if verification.is_some()
        || !matches!(
            (&r.state, status),
            (State::ReceiptPending, "confirmed") | (State::Failed, "finalized")
        )
        || !instruction_failure(detail, instructions.len())
    {
        return Err(invalid());
    }

    // The initial v5 intent verified this legacy, single-signature message.
    // Its 1232-byte wire limit keeps the compact account count to one byte.
    let message = STANDARD
        .decode(
            r.preparation["messageBase64"]
                .as_str()
                .ok_or_else(invalid)?,
        )
        .map_err(|_| invalid())?;
    let accounts = usize::from(*message.get(3).ok_or_else(invalid)?);
    let tokens = fee["tokenAccountCount"]
        .as_u64()
        .and_then(|n| usize::try_from(n).ok())
        .filter(|n| (required_accounts(r).count()..=accounts).contains(n))
        .ok_or_else(invalid)?;
    let read = |key: &str| {
        fee[key]
            .as_str()
            .and_then(|raw| raw.parse::<u64>().ok())
            .ok_or_else(invalid)
    };
    let before = read("payerNativeBefore")?;
    let after = read("payerNativeAfter")?;
    // An observed fee may differ from the estimate. The failed transaction
    // must have debited exactly that fee and retained no rent or token fill.
    let amount = before.checked_sub(after).ok_or_else(invalid)?;
    let fingerprint = |key: &str| fee[key].as_str().filter(|s| digest(s)).ok_or_else(invalid);
    let expected = projection(
        r,
        detail,
        amount,
        (before, after),
        (accounts, tokens),
        (
            fingerprint("transactionResultHash")?,
            fingerprint("metaProjectionHash")?,
        ),
    );
    if fee != &expected {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn failure_projection_binds_counts_and_canonical_amounts_before_finalization() {
        let mut r = super::super::tests::receipt();
        r.schema_version = 5;
        r.slot = Some(42);
        r.confirmation_status = Some("confirmed".into());
        r.state = State::ReceiptPending;
        r.preparation["instructions"] = json!([{}]);
        r.preparation["messageBase64"] = STANDARD.encode([1, 0, 0, 6]).into();
        let detail = json!({"InstructionError":[0,{"Custom":4}]});
        r.error = Some(json!({"code":"ONCHAIN_TRANSACTION_FAILED","detail":detail}));
        assert!(validate(&r).is_err());
        r.failure_fee = Some(projection(
            &r,
            &detail,
            2,
            (u64::MAX, u64::MAX - 2),
            (6, 2),
            (&"a".repeat(64), &"b".repeat(64)),
        ));
        validate(&r).unwrap();
        for (key, value) in [
            ("tokenAccountCount", json!(1)),
            ("tokenAccountCount", json!(7)),
            ("nativeAccountCount", json!(5)),
            ("payerNativeAfter", json!("018446744073709551613")),
            ("payerNativeBefore", json!("18446744073709551616")),
            ("metaProjectionHash", json!("x".repeat(64))),
            ("netSellAmountEstimate", json!("1")),
            ("unexpected", json!(true)),
        ] {
            let mut changed = r.clone();
            changed.failure_fee.as_mut().unwrap()[key] = value;
            assert!(validate(&changed).is_err(), "{key}");
        }
        r.confirmation_status = Some("finalized".into());
        assert!(validate(&r).is_err());
        r.state = State::Failed;
        validate(&r).unwrap();
        r.preparation["instructions"] = json!([]);
        assert!(validate(&r).is_err());
    }
}
