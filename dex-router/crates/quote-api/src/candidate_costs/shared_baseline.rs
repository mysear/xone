//! Compare the final shared transaction with the optimizer's best priced
//! single route. Its local execution is not a second VERIFIED transaction.
use super::{
    audited_cost, cost_token, fee_adjusted_objective, valuation_matches, PreferredOrdered,
    Selection,
};
use serde_json::{json, Value};
use xone_domain::{err, hash, Amount, Result};
use xone_execution_plan::Context;

fn comparable(quote: &Value) -> bool {
    let ranking = &quote["quality"]["costRanking"];
    ranking["executionSelection"]["scope"] == "LOCAL_EVM_EXECUTION_FEES"
        && ranking["scope"] == "LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY"
        && ranking["optimizer"]["best_single_route"].is_object()
}

fn mismatch() -> xone_domain::Error {
    err("SHARED_SINGLE_ROUTE_COMPARISON_MISMATCH")
}

pub(super) fn publish(
    quote: &mut Value,
    context: &Context,
    single: Option<&PreferredOrdered>,
) -> Result<()> {
    if !comparable(quote) {
        return Ok(());
    }
    let plan = match single.ok_or_else(mismatch)?.selection.as_ref() {
        Selection::ExactIn(c) => json!(c.plan),
        Selection::ExactOut(c) => json!(c.plan),
    };
    let comparison = build(quote, context, &plan)?;
    // The selected costs digest is part of the execution binding and quote ID.
    quote["costs"]["sourceEvidence"]["sharedSingleRouteComparisonHash"] =
        comparison["comparisonHash"].clone();
    quote["quality"]["sharedSingleRouteComparison"] = comparison;
    Ok(())
}

pub(crate) fn verify(quote: &Value, context: &Context) -> Result<()> {
    let comparison = quote["quality"].get("sharedSingleRouteComparison");
    let seal = quote["costs"]["sourceEvidence"].get("sharedSingleRouteComparisonHash");
    match (comparable(quote), comparison, seal) {
        (false, None, None) => Ok(()),
        (true, Some(row), Some(seal))
            if row["comparisonHash"] == *seal
                && build(quote, context, &row["singlePlan"])? == *row =>
        {
            Ok(())
        }
        _ => Err(mismatch()),
    }
}

fn build(quote: &Value, context: &Context, plan: &Value) -> Result<Value> {
    let ranking = &quote["quality"]["costRanking"];
    let choice = &ranking["executionSelection"];
    let baseline = &ranking["optimizer"]["best_single_route"];
    let exact_out = quote["kind"] == "EXACT_OUT";
    let allocation = &plan["allocation"];
    let [route] = allocation["routes"]
        .as_array()
        .ok_or_else(mismatch)?
        .as_slice()
    else {
        return Err(mismatch());
    };
    let path = if exact_out { route } else { &route["path"] };
    let pools = path["edges"]
        .as_array()
        .ok_or_else(mismatch)?
        .iter()
        .map(|edge| edge["pool_id"].as_str().ok_or_else(mismatch))
        .collect::<Result<Vec<_>>>()?;
    let mut commitment = plan.clone();
    let plan_hash = commitment
        .as_object_mut()
        .and_then(|fields| fields.remove("plan_hash"))
        .ok_or_else(mismatch)?;
    let plan_hash = plan_hash.as_str().ok_or_else(mismatch)?;
    let execution = &ranking["candidateExecutions"][plan_hash];
    let binding = execution["bindingHash"].as_str().ok_or_else(mismatch)?;
    let parse = |v: &Value| -> Result<Amount> {
        v.as_str()
            .ok_or_else(mismatch)?
            .parse()
            .map_err(|_| mismatch())
    };
    let input = parse(&route["amount_in"])?;
    let output = parse(&route["amount_out"])?;
    let amount_matches = if exact_out {
        allocation["target_output"] == quote["buyAmount"]
            && allocation["input_budget"] == quote["inputBudget"]
            && allocation["required_input"] == route["amount_in"]
            && output >= parse(&quote["buyAmount"])?
            && input <= parse(&quote["inputBudget"])?
    } else {
        allocation["sell_amount"] == quote["sellAmount"]
            && allocation["refund"] == "0"
            && allocation["sell_amount"] == route["amount_in"]
            && allocation["gross_buy_amount"] == route["amount_out"]
    };
    if !amount_matches
        || pools.is_empty()
        || baseline["pools"] != json!(pools)
        || hash(&commitment)? != plan_hash
        || plan["context"] != json!(context)
        || plan["snapshot"] != quote["snapshotRef"]
        || plan["economic_policy_hash"] != quote["economicPolicyHash"]
        || ranking["costAdjustmentApplied"] != true
        || choice["selectionHash"] != quote["executionSelectionHash"]
        || execution["quoteKind"] != quote["kind"]
        || execution["outcome"]["execution"]["status"] != "SUCCESS"
        || execution["outcome"]["matches_plan"] != true
        || execution["costs"]["scope"] != "DECLARED_LOCAL_EVM_TRANSACTION"
        || execution["bundleHash"] != ranking["selectedExecution"]["bundleHash"]
        || !valuation_matches(ranking, choice)
        || !valuation_matches(ranking, &execution["costs"]["transactionEconomics"])
    {
        return Err(mismatch());
    }
    let fee = audited_cost(execution, binding, context, &input, &output, exact_out)?
        .ok_or_else(mismatch)?;
    let objective =
        fee_adjusted_objective(if exact_out { &input } else { &output }, &fee, exact_out);
    let selected = fee_adjusted_objective(
        &parse(&choice[if exact_out { "input" } else { "output" }])?,
        &parse(&choice["feeAtoms"])?,
        exact_out,
    );
    if baseline["cost_token_units"] != fee.to_string()
        || baseline["signed_objective_token_units"] != objective.to_string()
        || choice["objectiveAtoms"] != selected.to_string()
    {
        return Err(mismatch());
    }
    // Independent verification can promote a lower-scoring fallback.
    // Keep the sign, including when either net objective is negative.
    let improvement = if exact_out {
        &objective - &selected
    } else {
        &selected - &objective
    };
    let mut result = json!({
        "scope":"EVALUATED_LOCAL_EVM_SINGLE_ROUTES", "mode":quote["kind"],
        "quoteViewId":quote["quoteViewId"], "requestHash":quote["requestHash"],
        "selectionHash":choice["selectionHash"], "token":cost_token(context, exact_out),
        "priceBookHash":choice["priceBookHash"], "publicationRevision":choice["publicationRevision"],
        "singlePlan":plan, "singlePlanHash":plan_hash, "singleBindingHash":binding,
        "singleExecutionHash":hash(execution)?, "pools":pools, "input":input, "output":output,
        "feeAtoms":fee, "objectiveAtoms":objective.to_string(),
        "selectedObjectiveAtoms":selected.to_string(), "improvementAtoms":improvement.to_string(),
    });
    result["comparisonHash"] = hash(&result)?.into();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn priced(exact_out: bool, selected: &str) -> (Value, Context) {
        let (context, mut execution) = super::super::tests::record("4");
        let kind = if exact_out { "EXACT_OUT" } else { "EXACT_IN" };
        let price = "book";
        execution["bundleHash"] = "bank".into();
        execution["quoteKind"] = kind.into();
        execution["outcome"]["execution"]["status"] = "SUCCESS".into();
        execution["outcome"]["matches_plan"] = true.into();
        execution["costs"]["scope"] = "DECLARED_LOCAL_EVM_TRANSACTION".into();
        execution["costs"]["transactionEconomics"]["priceBookHash"] = price.into();
        let edges = json!([{"pool_id":"pool"}]);
        let allocation = if exact_out {
            json!({"target_output":"10","input_budget":"20","required_input":"12",
                "routes":[{"amount_in":"12","amount_out":"10","edges":edges}]})
        } else {
            json!({"sell_amount":"12","refund":"0","gross_buy_amount":"10",
                "routes":[{"amount_in":"12","amount_out":"10","path":{"edges":edges}}]})
        };
        let mut plan = json!({"snapshot":"snapshot","context":context,
            "economic_policy_hash":"policy","allocation":allocation});
        let key = hash(&plan).unwrap();
        plan["plan_hash"] = key.clone().into();
        let units = selected.parse::<u32>().unwrap();
        let fee = if exact_out { units - 12 } else { 10 - units };
        let mut q = json!({
            "kind":kind,"quoteViewId":"view","requestHash":"request","snapshotRef":"snapshot",
            "executionSelectionHash":"selection","economicPolicyHash":"policy",
            "inputBudget":"20","buyAmount":"10","sellAmount":"12",
            "quality":{"costRanking":{
                "scope":"LOCAL_EVM_TRANSACTION_EXECUTION_FEES_ONLY","costAdjustmentApplied":true,
                "priceBookHash":price,"publicationRevision":0,
                "selectedExecution":{"bundleHash":"bank"},
                "candidateExecutions":{(key):execution},
                "optimizer":{"best_single_route":{"pools":["pool"],"cost_token_units":"4",
                    "signed_objective_token_units":if exact_out {"16"} else {"6"},
                    "selected_improvement_token_units":"1"}},
                "executionSelection":{"scope":"LOCAL_EVM_EXECUTION_FEES","selectionHash":"selection",
                    "priceBookHash":price,"publicationRevision":0,"input":"12","output":"10",
                    "feeAtoms":fee.to_string(),
                    "objectiveAtoms":selected}
            }}
        });
        let row = build(&q, &context, &plan).unwrap();
        q["costs"]["sourceEvidence"]["sharedSingleRouteComparisonHash"] =
            row["comparisonHash"].clone();
        q["quality"]["sharedSingleRouteComparison"] = row;
        (q, context)
    }

    #[test]
    fn shared_improvement_uses_final_objective_and_preserves_negative_fallbacks() {
        for (exact_out, selected, delta) in [
            (false, "9", "3"),
            (true, "13", "3"),
            (false, "5", "-1"),
            (true, "17", "-1"),
        ] {
            let (q, context) = priced(exact_out, selected);
            verify(&q, &context).unwrap();
            assert_eq!(
                q["quality"]["sharedSingleRouteComparison"]["improvementAtoms"],
                delta
            );
            for pointer in [
                "/quality/sharedSingleRouteComparison/singlePlan/snapshot",
                "/quality/sharedSingleRouteComparison/singleBindingHash",
                "/quality/sharedSingleRouteComparison/improvementAtoms",
                "/quality/costRanking/optimizer/best_single_route/pools/0",
                "/quality/costRanking/executionSelection/feeAtoms",
                "/quality/costRanking/publicationRevision",
                "/costs/sourceEvidence/sharedSingleRouteComparisonHash",
                "/quoteViewId",
                "/requestHash",
            ] {
                let mut changed = q.clone();
                *changed.pointer_mut(pointer).unwrap() = "changed".into();
                assert!(verify(&changed, &context).is_err(), "{pointer}");
            }
            let mut changed = q.clone();
            let hash = q["quality"]["sharedSingleRouteComparison"]["singlePlanHash"]
                .as_str()
                .unwrap();
            changed["quality"]["costRanking"]["candidateExecutions"][hash]["outcome"]
                ["receipt_hash"] = "swapped".into();
            assert!(verify(&changed, &context).is_err());
        }
    }

    #[test]
    fn no_comparison_without_a_comparable_local_single_execution() {
        let (mut q, context) = priced(false, "8");
        q["quality"]
            .as_object_mut()
            .unwrap()
            .remove("sharedSingleRouteComparison");
        q["costs"]["sourceEvidence"] = json!({});
        assert!(verify(&q, &context).is_err());
        for scope in ["GROSS_AMOUNTS", "LOCAL_EVM_SHARED_EXECUTION_FEES"] {
            q["quality"]["costRanking"]["executionSelection"]["scope"] = scope.into();
            publish(&mut q, &context, None).unwrap();
            verify(&q, &context).unwrap();
        }
        q["quality"]["costRanking"]["executionSelection"]["scope"] =
            "LOCAL_EVM_EXECUTION_FEES".into();
        q["quality"]["costRanking"]["optimizer"] = json!({});
        publish(&mut q, &context, None).unwrap();
        verify(&q, &context).unwrap();
    }
}
