//! Replay the constraints derivable from a v5 intent and its observation.
//! Raw account balances are not stored, so this is not a fresh RPC witness.
use super::{err, json, Receipt, Result, State, Value};
use crate::transaction_lifecycle::{receipt_minimum_slot, settlement_summary};

pub(super) fn validate(r: &Receipt) -> Result<()> {
    let invalid = || err("RECEIPT_JOURNAL_CORRUPT");
    let status = r.confirmation_status.as_deref();
    let error = r.error.as_ref();
    let code = error.and_then(|e| e["code"].as_str());
    let onchain = code == Some("ONCHAIN_TRANSACTION_FAILED");
    let code_only = error
        .and_then(Value::as_object)
        .is_some_and(|e| e.len() == 1);
    let unobserved = || {
        r.unobserved_height().is_some()
            && (r.expiry_review().is_some()
                || error
                    .and_then(Value::as_object)
                    .is_some_and(|e| e.len() == 2))
    };
    if status.is_some() != r.slot.is_some()
        || r.slot
            .is_some_and(|s| !receipt_minimum_slot(r).is_ok_and(|min| s >= min))
        || r.settlement.is_some() != matches!(r.state, State::Confirmed | State::Finalized)
    {
        return Err(invalid());
    }
    let valid = match r.state {
        State::Submitting | State::Submitted => status.is_none() && error.is_none(),
        State::Expired => status.is_none() && unobserved() && !r.missing_expiry_review(),
        State::Unknown => {
            status.is_none()
                && match code {
                    Some("SIGNATURE_NOT_OBSERVED") => unobserved(),
                    Some("TRANSACTION_LOCAL_SEND_SKIPPED") => true, // validate_local_skip checks the reason
                    Some(
                        "TRANSACTION_RPC_SIGNATURE_MISMATCH"
                        | "TRANSACTION_RPC_UNAVAILABLE"
                        | "TRANSACTION_RPC_LIMIT"
                        | "TRANSACTION_RPC_INVALID"
                        | "PREPARATION_RPC_SOURCE_INVALID"
                        | "PREPARATION_RPC_SOURCE_CHANGED"
                        | "PREPARATION_RPC_NOT_CONFIGURED"
                        | "UNKNOWN_CHAIN",
                    ) => code_only,
                    _ => false,
                }
        }
        State::Processed => status == Some("processed") && error.is_none(),
        State::ReceiptPending if onchain => {
            matches!(status, Some("processed" | "confirmed" | "finalized"))
        }
        State::ReceiptPending => {
            matches!(status, Some("confirmed" | "finalized"))
                && code_only
                && code == Some("RECEIPT_META_MISSING")
        }
        State::SettlementMismatch => {
            matches!(status, Some("confirmed" | "finalized"))
                && (onchain
                    || (code_only
                        && matches!(
                            code,
                            Some(
                                "RECEIPT_AMOUNT_MISMATCH"
                                    | "RECEIPT_TOKEN_IDENTITY"
                                    | "RECEIPT_TEMP_ACCOUNT_NOT_CLOSED"
                                    | "RECEIPT_ONCHAIN_FAILURE"
                                    | "RECEIPT_SLOT_MISMATCH"
                                    | "RECEIPT_WIRE_MISMATCH"
                                    | "SIGNED_TRANSACTION_INVALID"
                                    | "NATIVE_ECONOMICS_INVALID"
                            )
                        )))
        }
        State::Failed => status == Some("finalized") && onchain,
        State::Confirmed => status == Some("confirmed") && error.is_none(),
        State::Finalized => status == Some("finalized") && error.is_none(),
    };
    if !valid {
        return Err(invalid());
    }
    if let Some(fill) = &r.settlement {
        validate_fill(r, fill).map_err(|_| invalid())?;
    }
    Ok(())
}

fn validate_fill(r: &Receipt, fill: &Value) -> Result<()> {
    let invalid = || err("RECEIPT_AMOUNT_MISMATCH");
    let amount = |row: &Value, field: &str| {
        row[field]
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or_else(invalid)
    };
    let p = &r.preparation;
    let persistent = amount(fill, "actualPersistentRentLamports")?;
    let mut remaining = persistent;
    let mut credits = Vec::new();
    // Recreate rows in the plan's canonical order. Pre-existing accounts
    // cannot absorb rent. A planned creation can cost zero after a race.
    for key in xone_execution_preparation::solana_intermediate_accounts(p)? {
        let row = &fill["intermediateAccounts"][credits.len()];
        let credit = amount(row, "creditedTokenAmount")?;
        let rent = amount(row, "rentDepositNative")?;
        if !key.created && rent != 0 {
            return Err(invalid());
        }
        remaining = remaining.checked_sub(rent).ok_or_else(invalid)?;
        credits.push(json!({"address":key.address,"mint":key.mint,
            "creditedTokenAmount":credit.to_string(),"rentDepositNative":rent.to_string()}));
    }
    if remaining > 0
        && !(p["sourceAccountCreation"] == true && p["refundWrappedSource"] != true)
        && !(p["accountCreation"] == true && p["unwrapDestinationSol"] != true)
    {
        return Err(invalid());
    }
    let expected = settlement_summary(
        r,
        amount(fill, "actualInput")?,
        amount(fill, "actualOutput")?,
        amount(fill, "feeLamports")?,
        persistent,
        fill["payerLamportDelta"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .ok_or_else(invalid)?,
        credits,
    )?;
    if *fill != expected {
        return Err(invalid());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_uses_actual_fees_and_exact_out_limit_with_retained_wrap() {
        let mut r = crate::execution_receipts::tests::receipt();
        r.schema_version = 5;
        r.state = State::Confirmed;
        r.slot = Some(50);
        r.confirmation_status = Some("confirmed".into());
        r.context.sell_token = xone_domain::pump_amm::WSOL.into();
        r.preparation = json!({"ready":true,"observedSlot":49,"preparationHash":"p",
            "feeLamports":"5000","wrapLamports":"10","settlementAsset":"b",
            "quoteKind":"EXACT_OUT","quotedInput":"8","quotedOutput":"12",
            "requiredInput":"10","minBuyAmount":"12"});
        r.fee_preflight = Some(json!({"minimumSendContextSlot":50}));
        let fill = settlement_summary(&r, 9, 12, 6000, 0, -6010, vec![]).unwrap();
        r.settlement = Some(fill.clone());
        validate(&r).unwrap();
        for (key, wrong) in [
            ("actualInput", "11"),
            ("actualInput", "09"),
            ("actualOutput", "11"),
            ("payerLamportDelta", "-6009"),
            ("feeLamports", "5000"),
            ("maxSellAmount", "11"),
            ("settlementAsset", "foreign"),
        ] {
            let mut changed = fill.clone();
            changed[key] = wrong.into();
            r.settlement = Some(changed);
            assert!(validate(&r).is_err(), "{key}");
        }
        // Even a self-consistent cost object needs an account that can retain rent.
        r.settlement = Some(settlement_summary(&r, 9, 12, 6000, 1, -6011, vec![]).unwrap());
        assert!(validate(&r).is_err());
        r.preparation["accountCreation"] = true.into();
        validate(&r).unwrap();
    }
}
