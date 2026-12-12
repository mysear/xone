//! Derive the single-route reference from actual SBF debits and credits.
//! The controlled pair uses WSOL for the objective in both directions.
use super::{number, WSOL};
use serde_json::{json, Value};
use xone_domain::hash;

pub(super) fn verify(quote: &Value, request: &Value, parallel_pools: bool, price: u64) {
    let ranking = &quote["quality"]["costRanking"];
    let selected = &ranking["selectedExecution"];
    let applied = ranking["costAdjustmentApplied"].as_bool().unwrap();
    let out = request["kind"] == "EXACT_OUT";
    let split = quote["routes"].as_array().unwrap().len() > 1;
    let comparison = ranking.get("solanaSingleRouteComparison");
    if applied && split {
        assert!(parallel_pools);
        assert_eq!(selected["routePathEnds"], json!([1, 2]));
        let executions = ranking["candidateExecutions"].as_object().unwrap();
        assert_eq!(&executions[quote["planHash"].as_str().unwrap()], selected);
        let objective = |candidate: &Value| {
            assert_eq!(candidate["quoteViewId"], quote["quoteViewId"]);
            assert_eq!(candidate["snapshotRef"], quote["snapshotRef"]);
            for field in ["caller", "recipient", "sellToken", "buyToken"] {
                assert_eq!(candidate[field], request[field]);
            }
            let mut raw = candidate.clone();
            let seal = raw.as_object_mut().unwrap().remove("bindingHash").unwrap();
            assert_eq!(seal, hash(&raw).unwrap());
            let fee = i128::from(number(&candidate["feeBank"], "networkFeeLamports"));
            assert_eq!(candidate["feeAtoms"], fee.to_string());
            if out {
                assert_eq!(candidate["actualOutput"], request["buyAmount"]);
                i128::from(number(candidate, "actualInput")) + fee
            } else {
                assert_eq!(candidate["actualInput"], request["sellAmount"]);
                i128::from(number(candidate, "actualOutput")) - fee
            }
        };
        let mut singles: Vec<_> = executions
            .iter()
            .filter(|(_, e)| e.get("routeLegs").is_none() && e["rejection"].is_null())
            .map(|(plan, e)| {
                assert_eq!(e["planHash"], plan.as_str());
                (plan, objective(e))
            })
            .collect();
        assert_eq!(singles.len(), 2);
        assert_eq!(singles[0].1, singles[1].1);
        singles.sort_by_key(|&(plan, score)| (if out { score } else { -score }, plan));
        let (plan, baseline) = singles[0];
        let winner = objective(selected);
        let gain = if out {
            baseline - winner
        } else {
            winner - baseline
        };
        assert!(gain > 0);
        if price > 0 {
            assert_eq!(gain, 1);
        }
        let expected = json!({
            "scope":"EVALUATED_SAME_BANK_SOLANA_SINGLE_ROUTES",
            "singlePlanHash":plan, "singleEvidenceHash":executions[plan]["bindingHash"],
            "selectedPlanHash":quote["planHash"], "selectedEvidenceHash":selected["bindingHash"],
            "token":WSOL, "singleObjectiveAtoms":baseline.to_string(),
            "selectedObjectiveAtoms":winner.to_string(), "improvementAtoms":gain.to_string()
        });
        assert_eq!(comparison, Some(&expected));
        eprintln!("exact_out={out} price={price} single_net={baseline} split_net={winner} improvement={gain}");
    } else {
        assert!(comparison.is_none());
    }

    let mut identity = json!({
        "request_hash": quote["requestHash"], "plan_hash": quote["planHash"],
        "expires": quote["validity"]["expiresAtMs"],
        "execution_binding_hash": hash(&quote["executionBinding"]).unwrap(),
        "solana_fee_binding":{"evidence_hash":selected["bindingHash"],"cost_adjustment_applied":applied}
    });
    if let Some(value) = comparison {
        identity["solana_fee_binding"]["single_route_comparison_hash"] =
            hash(value).unwrap().into();
    }
    if let Some(value) = quote.get("routeSettlementHash") {
        identity["route_settlement_hash"] = value.clone();
    }
    let verification = &quote["verification"];
    if verification["level"] == "VERIFIED" {
        identity["verified_execution_block_hash"] =
            verification["executionContextBlockHash"].clone();
        identity["verified_solana_evidence_id"] = hash(selected).unwrap().into();
    }
    let prefix = if out { "xo-" } else { "" };
    assert_eq!(
        quote["quoteId"],
        format!("{prefix}{}", hash(&identity).unwrap())
    );

    if parallel_pools && price > 0 {
        if let Some(folder) = std::env::var_os("XONE_SOLANA_COMPARISON_DIR") {
            let shape = if !applied {
                "fallback"
            } else if split {
                "split"
            } else {
                "single"
            };
            let mode = if out { "exact-out" } else { "exact-in" };
            let path = std::path::PathBuf::from(folder);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(
                path.join(format!("{shape}-{mode}.json")),
                serde_json::to_vec(&json!({"request":request,"quote":quote})).unwrap(),
            )
            .unwrap();
        }
    }
}
