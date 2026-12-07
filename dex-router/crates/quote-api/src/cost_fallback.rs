//! Design §13.1: absent reliable costs/valuation, rank raw amounts within the
//! declared search constraints. An arbitrary token amount is not a chain fee.
use serde_json::{json, Value};
use xone_domain::Amount;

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
    costs.insert("chainFeeCompleteness".into(), "VERIFIED_EVM_EXECUTION_ONLY".into());
    costs.insert("feeBreakdown".into(), json!([{"kind":"EVM_EXECUTION","amountNative":fee}]));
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
    publish_verified_native_fee(&mut quote, &json!({"gasUsed":21000,"evidenceHash":"proof",
        "executionFee":{"amountWei":"84000"}}));
    assert_eq!(quote["costs"]["gasNative"], "84000");
    assert_eq!(quote["costs"]["sourceEvidence"]["nodeEvidenceHash"], "proof");
    assert_eq!(quote["quality"]["costRanking"]["costAdjustmentApplied"], false);
    assert!(quote["netBuyAmountEstimate"].is_null());
    assert!(quote["costs"]["totalNativeEstimate"].is_null());
}
