//! Design §13.1: absent reliable costs/valuation, rank raw amounts within the
//! declared search constraints. An arbitrary token amount is not a chain fee.
use serde_json::{json, Value};
use xone_domain::{err, Amount, Result};
use xone_optimizer::cost_scoring::fee_adjusted_objective;

pub(super) fn costs(configured_activation_cost: &Amount) -> Value {
    json!({
        "unavailableReason":"CHAIN_FEE_MODEL_NOT_IMPLEMENTED",
        "gasUnits":Value::Null,"gasNative":Value::Null,
        "l1DataNative":Value::Null,"approvalNative":Value::Null,
        "totalNativeEstimate":Value::Null,"feeBreakdown":[],
        "proposalActivationCostBuyToken":"0",
        "ignoredConfiguredActivationCostBuyToken":configured_activation_cost,
        "configuredActivationCostApplied":false,
        "deductedFromQuoteOutput":false,
        "chainFeeCompleteness":"UNAVAILABLE",
        "tokenValuationStatus":"UNAVAILABLE"
    })
}

pub(super) fn ranking(exact_out: bool) -> Value {
    json!({
        "version":"xone-cost-unavailable-ranking/1",
        "objective":if exact_out {"MINIMUM_REQUIRED_SELL_AMOUNT"} else {"MAXIMUM_GROSS_BUY_AMOUNT"},
        "scope":"EVALUATED_CANDIDATES_AND_ORDERED_ALLOCATION_GRID",
        "costAdjustmentApplied":false,
        "chainFeeCompleteness":"UNAVAILABLE",
        "tokenValuationStatus":"UNAVAILABLE"
    })
}

const PARTIAL: &str = "COMPLETE_CHAIN_COST_COVERAGE_UNAVAILABLE";
const UNPRICED: &str = "AUTHORIZED_TOKEN_PRICE_UNAVAILABLE";

// A verified replacement or a shared route can change both amounts and costs.
// Publish only after that selection, never from the original optimizer winner.
pub(super) fn publish_amount(quote: &mut Value, token: &str) -> Result<()> {
    let costs = &quote["costs"];
    let ranking = &quote["quality"]["costRanking"];
    let exact_out = quote["kind"] == "EXACT_OUT";
    let economics = &costs["transactionEconomics"];
    let completeness = &costs["chainFeeCompleteness"];
    let unavailable = if completeness == "UNAVAILABLE" {
        if let Some(reasons) = ranking["unavailableReasons"].as_object() {
            reasons
                .keys()
                .next()
                .filter(|_| reasons.len() == 1)
                .map_or("SELECTED_EXECUTION_FEE_UNAVAILABLE", String::as_str)
        } else {
            "CHAIN_FEE_MODEL_NOT_IMPLEMENTED"
        }
    } else if quote["chainKey"] == "evm:42161" && completeness == "LOCAL_EVM_ONLY" {
        super::candidate_costs::ARBITRUM_UNAVAILABLE
    } else {
        economics[if exact_out {
            "sellUnavailableReason"
        } else {
            "buyUnavailableReason"
        }]
        .as_str()
        .unwrap_or(UNPRICED)
    };
    let adjusted = adjusted_amount(quote, token, exact_out)?;
    let reason = (if adjusted.is_null() {
        unavailable
    } else {
        PARTIAL
    })
    .to_owned();
    if completeness == "UNAVAILABLE" || completeness == "PREPARED_MESSAGE_SBF_NETWORK_FEE" {
        quote["costs"]["unavailableReason"] = reason.clone().into();
    }
    quote["unavailableReason"] = reason.into();
    quote["feeAdjustedAmount"] = adjusted;
    Ok(())
}

fn adjusted_amount(quote: &Value, token: &str, exact_out: bool) -> Result<Value> {
    let bad = || err("CANDIDATE_COST_DISCLOSURE_BINDING");
    let costs = &quote["costs"];
    let source = &costs["sourceEvidence"];
    let completeness = &costs["chainFeeCompleteness"];
    let applied = quote["quality"]["costRanking"]["costAdjustmentApplied"] == true;
    let (fee, timestamp) = if completeness == "LOCAL_EVM_ONLY" || completeness == super::arbitrum_fee::SCOPE {
        let economics = &costs["transactionEconomics"];
        let estimated = completeness == super::arbitrum_fee::SCOPE;
        if (estimated && quote["chainKey"] != "evm:42161")
            || (quote["chainKey"] == "evm:42161" && !economics.is_null()
                && (!estimated
                    || economics["costBasis"] != super::transaction_economics::ARBITRUM_COST_BASIS
                    || !costs["estimatedPayerNetNativeDebit"].is_string()
                    || economics["payerNetNativeDebit"] != costs["estimatedPayerNetNativeDebit"]))
        {
            return Err(bad());
        }
        let fee = &economics[if exact_out {
            "sellTokenFee"
        } else {
            "buyTokenFee"
        }];
        if !fee.is_null()
            && (economics["deductedFromQuoteOutput"] != false
                || economics["bindingHash"] != costs["bindingHash"]
                || economics["actualInput"] != quote["consumedIn"]
                || economics["actualOutput"] != quote["grossBuyAmount"]
                || economics[if exact_out { "sellPrice" } else { "buyPrice" }]["token"] != token
                || !economics["valuationTimestampMs"].is_u64())
        {
            return Err(bad());
        }
        (fee, &economics["valuationTimestampMs"])
    } else if completeness == "PREPARED_MESSAGE_SBF_NETWORK_FEE" {
        let price = &source["tokenValuation"];
        if costs["tokenValuationStatus"] == "NATIVE_UNIT_IDENTITY" {
            // SOL and wrapped SOL have the same unit. Rent is a deposit, not a fee.
            (&costs["networkFeeNative"], &Value::Null)
        } else {
            if !price.is_null() && !price["pricedAtMs"].is_u64() {
                return Err(bad());
            }
            (&price["feeTokenAtoms"], &price["pricedAtMs"])
        }
    } else {
        (&Value::Null, &Value::Null)
    };
    if fee.is_null() && !applied {
        return Ok(Value::Null);
    }
    let base = &quote[if exact_out {
        "consumedIn"
    } else {
        "grossBuyAmount"
    }];
    let parse = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<Amount>().ok())
            .ok_or_else(bad)
    };
    let signed = fee_adjusted_objective(&parse(base)?, &parse(fee)?, exact_out).to_string();
    let objective = &costs["rankingObjective"];
    if costs["deductedFromQuoteOutput"] != false
        || costs["quoteRankingApplied"] != applied
        || source["planHash"] != quote["planHash"]
        || source["quoteViewId"] != quote["quoteViewId"]
        || source["snapshotRef"] != quote["snapshotRef"]
        || costs["executionSelectionHash"] != quote["executionSelectionHash"]
        || (applied
            && (objective["feeAtoms"] != *fee
                || objective["token"] != token
                || objective["signedAmountAtoms"] != signed
                || objective["chainFeeCompleteness"] != *completeness))
    {
        return Err(bad());
    }
    Ok(json!({"token":token, "baseAtoms":base, "feeAtoms":fee,
        "signedAmountAtoms":signed, "chainFeeCompleteness":completeness,
        "rankingApplied":applied, "valuationTimestampMs":timestamp}))
}

#[cfg(test)]
mod amount_tests {
    use super::*;

    fn quote() -> Value {
        json!({"kind":"EXACT_IN","planHash":"plan","quoteViewId":"view","snapshotRef":{"id":1},
            "consumedIn":"4","grossBuyAmount":"2","netBuyAmountEstimate":null,
            "quality":{"costRanking":{"costAdjustmentApplied":false}},
            "costs":{"chainFeeCompleteness":"LOCAL_EVM_ONLY","bindingHash":"binding",
                "deductedFromQuoteOutput":false,"quoteRankingApplied":false,
                "sourceEvidence":{"planHash":"plan","quoteViewId":"view","snapshotRef":{"id":1}},
                "transactionEconomics":{"actualInput":"4","actualOutput":"2",
                    "bindingHash":"binding","deductedFromQuoteOutput":false,
                    "buyPrice":{"token":"B"},"buyTokenFee":"7",
                    "sellPrice":{"token":"A"},"sellTokenFee":"1","valuationTimestampMs":8}}})
    }

    #[test]
    fn arbitrum_distinguishes_missing_posting_fee_from_unpriced_and_partial_estimates() {
        let mut q = quote();
        q["chainKey"] = "evm:42161".into();
        let mut economics = q["costs"]["transactionEconomics"].take();
        publish_amount(&mut q, "B").unwrap();
        assert_eq!(q["unavailableReason"], crate::candidate_costs::ARBITRUM_UNAVAILABLE);
        assert!(q["feeAdjustedAmount"].is_null());

        q["costs"]["chainFeeCompleteness"] = crate::arbitrum_fee::SCOPE.into();
        publish_amount(&mut q, "B").unwrap();
        assert_eq!(q["unavailableReason"], UNPRICED);
        assert!(q["feeAdjustedAmount"].is_null());

        economics["costBasis"] = crate::transaction_economics::ARBITRUM_COST_BASIS.into();
        economics["payerNetNativeDebit"] = "7".into();
        q["costs"]["transactionEconomics"] = economics;
        q["costs"]["estimatedPayerNetNativeDebit"] = "7".into();
        publish_amount(&mut q, "B").unwrap();
        assert_eq!(q["feeAdjustedAmount"]["signedAmountAtoms"], "-5");
        assert_eq!(q["unavailableReason"], PARTIAL);
        q["kind"] = "EXACT_OUT".into();
        publish_amount(&mut q, "A").unwrap();
        assert_eq!(q["feeAdjustedAmount"]["signedAmountAtoms"], "5");
        q["costs"]["estimatedPayerNetNativeDebit"] = "6".into();
        assert!(publish_amount(&mut q, "A").is_err());
    }

    #[test]
    fn unranked_known_fees_keep_signed_and_full_width_amounts() {
        let mut q = quote();
        publish_amount(&mut q, "B").unwrap();
        assert_eq!(q["feeAdjustedAmount"]["signedAmountAtoms"], "-5");
        assert_eq!(q["feeAdjustedAmount"]["rankingApplied"], false);
        assert_eq!(q["grossBuyAmount"], "2");
        assert_eq!(q["unavailableReason"], PARTIAL);
        assert!(q["netBuyAmountEstimate"].is_null());

        let mut q = quote();
        q["kind"] = "EXACT_OUT".into();
        let wide = num_bigint::BigUint::from(1u8) << 256usize;
        let max = (&wide - 1u8).to_string();
        q["consumedIn"] = max.clone().into();
        q["costs"]["transactionEconomics"]["actualInput"] = max.into();
        publish_amount(&mut q, "A").unwrap();
        assert_eq!(
            q["feeAdjustedAmount"]["signedAmountAtoms"],
            wide.to_string()
        );
    }

    #[test]
    fn missing_target_price_never_borrows_the_opposite_fee() {
        let mut q = quote();
        let economics = &mut q["costs"]["transactionEconomics"];
        economics["buyTokenFee"] = Value::Null;
        economics["buyUnavailableReason"] = "NATIVE_VALUATION_EXPIRED".into();
        publish_amount(&mut q, "B").unwrap();
        assert!(q["feeAdjustedAmount"].is_null());
        assert_eq!(q["unavailableReason"], "NATIVE_VALUATION_EXPIRED");
    }

    #[test]
    fn reject_duplicate_deductions_and_other_plan_evidence() {
        for (path, value) in [
            ("/costs/deductedFromQuoteOutput", json!(true)),
            (
                "/costs/transactionEconomics/deductedFromQuoteOutput",
                json!(true),
            ),
            ("/costs/transactionEconomics/actualOutput", json!("3")),
            (
                "/costs/transactionEconomics/valuationTimestampMs",
                Value::Null,
            ),
            ("/costs/transactionEconomics/buyPrice/token", json!("A")),
            ("/costs/sourceEvidence/planHash", json!("other")),
            ("/costs/sourceEvidence/quoteViewId", json!("old")),
        ] {
            let mut q = quote();
            *q.pointer_mut(path).unwrap() = value;
            assert!(publish_amount(&mut q, "B").is_err(), "{path}");
        }
    }
}

pub(super) fn publish_verified_native_fee(quote: &mut Value, node: &Value) {
    if quote["quality"]["costRanking"]["costAdjustmentApplied"] == true {
        return;
    }
    let (Some(gas_units), Some(fee), Some(evidence_hash)) = (
        node["gasUsed"].as_u64(),
        node["executionFee"]["amountWei"].as_str(),
        node["evidenceHash"].as_str(),
    ) else {
        return;
    };
    let plan_hash = quote["planHash"].clone();
    let Some(costs) = quote["costs"].as_object_mut() else {
        return;
    };
    costs.remove("unavailableReason");
    costs.insert("gasUnits".into(), gas_units.to_string().into());
    costs.insert("gasNative".into(), fee.into());
    costs.insert(
        "chainFeeCompleteness".into(),
        "VERIFIED_EVM_EXECUTION_ONLY".into(),
    );
    costs.insert(
        "feeBreakdown".into(),
        json!([{"kind":"EVM_EXECUTION","amountNative":fee}]),
    );
    costs.insert("sourceEvidence".into(), json!({
        "kind":"CANONICAL_RPC_SIMULATED_EXECUTION", "planHash":plan_hash, "nodeEvidenceHash":evidence_hash,
    }));
}

#[test]
fn independent_node_fee_adds_native_atoms_without_changing_the_gross_objective() {
    let mut quote = json!({"planHash":"plan", "netBuyAmountEstimate":null,
        "costs":costs(&Amount::zero()), "quality":{"costRanking":ranking(false)}});
    publish_verified_native_fee(&mut quote, &json!({"gasUsed":21000,"evidenceHash":"proof"}));
    assert!(quote["costs"]["gasNative"].is_null());
    publish_verified_native_fee(
        &mut quote,
        &json!({"gasUsed":21000,"evidenceHash":"proof",
        "executionFee":{"amountWei":"84000"}}),
    );
    assert_eq!(quote["costs"]["gasNative"], "84000");
    assert_eq!(
        quote["costs"]["sourceEvidence"]["nodeEvidenceHash"],
        "proof"
    );
    assert_eq!(
        quote["quality"]["costRanking"]["costAdjustmentApplied"],
        false
    );
    assert!(quote["netBuyAmountEstimate"].is_null());
    assert!(quote["costs"]["totalNativeEstimate"].is_null());
}
