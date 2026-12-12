//! Compare whole executed messages, never individual legs or unpriced proposals.
use super::*;

fn bad() -> xone_domain::Error {
    err("SOLANA_CANDIDATE_COST_BINDING")
}

fn atoms(value: &Value) -> Result<u64> {
    let raw = value.as_str().ok_or_else(bad)?;
    let amount = raw.parse::<u64>().map_err(|_| bad())?;
    if amount == 0 || amount.to_string() != raw {
        return Err(bad());
    }
    Ok(amount)
}

// A multi-hop swap still counts as a single path. Check the SBF path
// boundaries before using them to distinguish it from an atomic split.
fn single_path(execution: &Value) -> Result<bool> {
    let Some(legs) = execution.get("routeLegs") else {
        if [
            "routePathEnds",
            "routeIntermediateBalancesReconciled",
            "routeAtaCreations",
        ]
        .iter()
        .any(|key| execution.get(key).is_some())
        {
            return Err(bad());
        }
        return Ok(true);
    };
    let legs = legs
        .as_array()
        .filter(|v| (2..=8).contains(&v.len()))
        .ok_or_else(bad)?;
    let ends = execution["routePathEnds"].as_array().ok_or_else(bad)?;
    let (mut start, mut sold, mut bought) = (0, 0u64, 0u64);
    for end in ends {
        let end = end
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad)?;
        let path = legs.get(start..end).ok_or_else(bad)?;
        let first = path.first().ok_or_else(bad)?;
        let last = path.last().ok_or_else(bad)?;
        if first["sellToken"] != execution["sellToken"]
            || last["buyToken"] != execution["buyToken"]
            || first["orcaTwoHop"] == "SECOND"
            || last["orcaTwoHop"] == "FIRST"
        {
            return Err(bad());
        }
        for pair in path.windows(2) {
            if pair[0]["buyToken"].as_str().is_none()
                || pair[0]["buyToken"] != pair[1]["sellToken"]
                || pair[0]["output"] != pair[1]["input"]
                || (pair[0]["orcaTwoHop"] == "FIRST") != (pair[1]["orcaTwoHop"] == "SECOND")
            {
                return Err(bad());
            }
            atoms(&pair[0]["output"])?;
        }
        sold = sold.checked_add(atoms(&first["input"])?).ok_or_else(bad)?;
        bought = bought
            .checked_add(atoms(&last["output"])?)
            .ok_or_else(bad)?;
        start = end;
    }
    if start != legs.len()
        || execution["actualInput"] != sold.to_string()
        || execution["actualOutput"] != bought.to_string()
        || execution["routeIntermediateBalancesReconciled"] != true
    {
        return Err(bad());
    }
    Ok(ends.len() == 1)
}

#[derive(Default)]
pub(super) struct BestSingle<'a>(Option<(&'a Value, BigInt)>);

impl<'a> BestSingle<'a> {
    pub(super) fn consider(
        &mut self,
        execution: &'a Value,
        score: BigInt,
        exact_out: bool,
    ) -> Result<()> {
        if single_path(execution)?
            && self.0.as_ref().is_none_or(|(old, best)| {
                OrdinaryFeeBounds::improves(&score, best, exact_out)
                    || (&score == best && execution["planHash"].as_str() < old["planHash"].as_str())
            })
        {
            self.0 = Some((execution, score));
        }
        Ok(())
    }

    pub(super) fn comparison(
        self,
        selected: &Value,
        token: &str,
        objective: &BigInt,
        exact_out: bool,
    ) -> Result<Option<Value>> {
        let Some((single, score)) = self.0 else {
            return Ok(None);
        };
        if single_path(selected)? {
            return Ok(None);
        }
        let improvement = if exact_out {
            &score - objective
        } else {
            objective - &score
        };
        Ok(Some(json!({
            "scope":"EVALUATED_SAME_BANK_SOLANA_SINGLE_ROUTES",
            "singlePlanHash":single["planHash"], "singleEvidenceHash":single["bindingHash"],
            "selectedPlanHash":selected["planHash"], "selectedEvidenceHash":selected["bindingHash"],
            "token":token,"singleObjectiveAtoms":score.to_string(),
            "selectedObjectiveAtoms":objective.to_string(),"improvementAtoms":improvement.to_string()
        })))
    }
}

// The quote ID commits to the comparison and hence both evidence hashes.
// Check the actual evidence when reconstructing that ID from a cached quote.
pub(super) fn verify_sources(ranking: &Value, comparison: &Value) -> Result<()> {
    let selected = &ranking["selectedExecution"];
    if ranking["costAdjustmentApplied"] != true
        || ranking["selectedPlanHash"] != comparison["selectedPlanHash"]
        || ranking["optimizer"]["signed_objective_token_units"]
            != comparison["selectedObjectiveAtoms"]
        || comparison["selectedPlanHash"] == comparison["singlePlanHash"]
    {
        return Err(bad());
    }
    for (plan, binding) in [
        ("singlePlanHash", "singleEvidenceHash"),
        ("selectedPlanHash", "selectedEvidenceHash"),
    ] {
        let hash = comparison[plan].as_str().ok_or_else(bad)?;
        let execution = &ranking["candidateExecutions"][hash];
        if execution["planHash"] != hash
            || execution["bindingHash"] != comparison[binding]
            || !execution["rejection"].is_null()
            || (plan == "selectedPlanHash" && execution != selected)
        {
            return Err(bad());
        }
        super::verify_solana_seal(execution)?;
    }
    let single =
        &ranking["candidateExecutions"][comparison["singlePlanHash"].as_str().ok_or_else(bad)?];
    let exact_out = !selected["targetOutput"].is_null();
    let token = selected[if exact_out { "sellToken" } else { "buyToken" }]
        .as_str()
        .ok_or_else(bad)?;
    let score = |row: &Value| -> Result<BigInt> {
        let base = if exact_out {
            &row["actualInput"]
        } else {
            &row["actualOutput"]
        };
        let fee = if row["tokenValuation"].is_null() {
            &row["feeAtoms"]
        } else {
            &row["tokenValuation"]["feeTokenAtoms"]
        };
        Ok(fee_adjusted_objective(
            &base.as_str().ok_or_else(bad)?.parse()?,
            &fee.as_str().ok_or_else(bad)?.parse()?,
            exact_out,
        ))
    };
    let mut best = BestSingle::default();
    best.consider(single, score(single)?, exact_out)?;
    if best
        .comparison(selected, token, &score(selected)?, exact_out)?
        .as_ref()
        != Some(comparison)
    {
        return Err(bad());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sealed(mut data: Value) -> Value {
        data["bindingHash"] = xone_domain::hash(&data).unwrap().into();
        data
    }

    #[test]
    fn signed_single_route_ties_use_plan_order_and_bind_both_executions() {
        let selected = sealed(json!({"planHash":"s","sellToken":"A","buyToken":"C",
            "actualInput":"10","actualOutput":"12","feeAtoms":"13",
            "routeIntermediateBalancesReconciled":true,"routePathEnds":[1,2],
            "routeLegs":[{"sellToken":"A","buyToken":"C","input":"4","output":"5"},
                         {"sellToken":"A","buyToken":"C","input":"6","output":"7"}]}));
        let multi = sealed(json!({"planHash":"a","sellToken":"A","buyToken":"C",
            "actualInput":"10","actualOutput":"11","feeAtoms":"15",
            "routeIntermediateBalancesReconciled":true,"routePathEnds":[2],
            "routeLegs":[{"sellToken":"A","buyToken":"B","input":"10","output":"8"},
                         {"sellToken":"B","buyToken":"C","input":"8","output":"11"}]}));
        let direct =
            sealed(json!({"planHash":"b","actualInput":"10","actualOutput":"10","feeAtoms":"14"}));
        let mut best = BestSingle::default();
        best.consider(&direct, (-4).into(), false).unwrap();
        best.consider(&multi, (-4).into(), false).unwrap();
        let comparison = best
            .comparison(&selected, "C", &(-1).into(), false)
            .unwrap()
            .unwrap();
        assert_eq!(comparison["singlePlanHash"], "a");
        assert_eq!(comparison["improvementAtoms"], "3");
        let ranking = json!({"version":"xone-solana-candidate-execution-costs/1",
            "costAdjustmentApplied":true,"optimizer":{"signed_objective_token_units":"-1"},
            "selectedExecution":selected,"selectedPlanHash":"s",
            "candidateExecutions":{"s":selected,"a":multi,"b":direct},
            "solanaSingleRouteComparison":comparison});
        let mut identity = json!({});
        bind_solana_fee(&mut identity, Some(&ranking)).unwrap();
        assert_eq!(
            identity["solana_fee_binding"]["single_route_comparison_hash"],
            xone_domain::hash(&comparison).unwrap()
        );
        for path in [
            "/candidateExecutions/a/feeAtoms",
            "/candidateExecutions/s/feeAtoms",
            "/solanaSingleRouteComparison/singleEvidenceHash",
            "/solanaSingleRouteComparison/improvementAtoms",
        ] {
            let mut changed = ranking.clone();
            *changed.pointer_mut(path).unwrap() = "25".into();
            assert!(
                bind_solana_fee(&mut json!({}), Some(&changed)).is_err(),
                "{path}"
            );
        }
        for ends in [
            json!([]),
            json!([1]),
            json!([0, 2]),
            json!([2, 2]),
            json!([1, 2]),
            json!([3]),
        ] {
            let mut changed = multi.clone();
            changed["routePathEnds"] = ends;
            assert!(single_path(&changed).is_err());
        }
    }
}
