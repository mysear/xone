//! A fee measurement belongs to the ordered paths that were simulated.
//! Identical aggregate debits and credits do not identify a split or its hops.
use serde_json::{json, Value};
use xone_domain::{err, Result};

fn atoms(value: &Value) -> Result<u64> {
    let bad = || err("SOLANA_CANDIDATE_ROUTE_BINDING");
    let amount = value
        .as_str()
        .ok_or_else(bad)?
        .parse::<u64>()
        .map_err(|_| bad())?;
    if value != &amount.to_string() {
        return Err(bad());
    }
    Ok(amount)
}

pub(crate) fn verify_route_binding(quote: &Value, evidence: &Value) -> Result<()> {
    let bad = || err("SOLANA_CANDIDATE_ROUTE_BINDING");
    let out = quote["kind"] == "EXACT_OUT";
    let routes = quote["routes"]
        .as_array()
        .filter(|r| !r.is_empty())
        .ok_or_else(bad)?;
    if routes.len() == 1 {
        let path = if out { &routes[0] } else { &routes[0]["path"] };
        if path["edges"]
            .as_array()
            .is_some_and(|edges| edges.len() == 1)
        {
            if [
                "routeLegs",
                "routePathEnds",
                "routeAtaCreations",
                "routeIntermediateBalancesReconciled",
            ]
            .iter()
            .any(|key| evidence.get(*key).is_some())
            {
                return Err(bad());
            }
            return Ok(());
        }
    }
    let legs = evidence["routeLegs"].as_array().ok_or_else(bad)?;
    let ends = evidence["routePathEnds"].as_array().ok_or_else(bad)?;
    let settlements = quote["routeSettlements"].as_array().ok_or_else(bad)?;
    let plan = quote["planHash"].as_str().ok_or_else(bad)?;
    let expected = if out {
        crate::exact_out::settlement_hash(plan, &quote["routeSettlements"])?
    } else {
        crate::exact_in_settlement_hash(plan, &quote["routeSettlements"])?
    };
    if evidence["routeIntermediateBalancesReconciled"] != true
        || quote["routeSettlementHash"] != expected
        || ends.len() != routes.len()
        || settlements.len() != routes.len()
    {
        return Err(bad());
    }
    let mut start = 0;
    let mut sold = 0u64;
    let mut bought = 0u64;
    for (i, route) in routes.iter().enumerate() {
        let path = if out { route } else { &route["path"] };
        let edges = path["edges"]
            .as_array()
            .filter(|e| !e.is_empty())
            .ok_or_else(bad)?;
        let tokens = path["tokens"].as_array().ok_or_else(bad)?;
        let end = start + edges.len();
        let rows = legs.get(start..end).ok_or_else(bad)?;
        let settlement = &settlements[i];
        let trace = if out { path } else { settlement };
        let amounts = trace["amounts"].as_array().ok_or_else(bad)?;
        if ends[i] != end
            || settlement["routeIndex"] != i
            || tokens.len() != edges.len() + 1
            || amounts.len() != tokens.len()
            || route["amount_in"] != amounts[0]
            || route["amount_out"] != amounts[edges.len()]
            || path["amount_in"] != route["amount_in"]
            || path["amount_out"] != route["amount_out"]
            || tokens[0] != evidence["sellToken"]
            || tokens[edges.len()] != evidence["buyToken"]
            || (!out && settlement["tokens"] != path["tokens"])
            || (out
                && !settlement["hops"]
                    .as_array()
                    .is_some_and(|h| h.len() == edges.len()))
        {
            return Err(bad());
        }
        sold = sold
            .checked_add(atoms(&route["amount_in"])?)
            .ok_or_else(bad)?;
        bought = bought
            .checked_add(atoms(&route["amount_out"])?)
            .ok_or_else(bad)?;
        let mut transfers = Vec::new();
        for (j, (edge, row)) in edges.iter().zip(rows).enumerate() {
            let first = edge["orca_two_hop"] == true;
            let second = j > 0 && edges[j - 1]["orca_two_hop"] == true;
            let pair = if first {
                Some("FIRST")
            } else if second {
                Some("SECOND")
            } else {
                None
            };
            if (first && second)
                || row["orcaTwoHop"] != json!(pair)
                || edge["pool_id"] != row["poolId"]
                || edge["protocol"] != row["protocol"]
                || edge["to"] != tokens[j + 1]
                || row["sellToken"] != tokens[j]
                || row["buyToken"] != tokens[j + 1]
                || row["input"] != amounts[j]
                || row["output"] != amounts[j + 1]
            {
                return Err(bad());
            }
            // A native Whirlpool pair debits the first vault once. Withheld
            // tokens are accounted for by the receiving vault on the next leg.
            let fee = if first {
                atoms(&rows.get(j + 1).ok_or_else(bad)?["inputTransferFee"])?
            } else {
                0
            };
            let delivered = atoms(&row["output"])?
                .checked_sub(fee)
                .filter(|n| *n > 0)
                .ok_or_else(bad)?
                .to_string();
            if out {
                let hop = &settlement["hops"][j];
                if hop["poolId"] != row["poolId"]
                    || hop["tokenIn"] != row["sellToken"]
                    || hop["tokenOut"] != row["buyToken"]
                    || hop["amountIn"] != row["input"]
                    || hop["amountDelivered"] != delivered
                    || (j + 1 < rows.len() && hop["nextHopInput"] != delivered)
                    || (fee > 0
                        && (hop["intermediateTransferFee"] != fee.to_string()
                            || hop["amountDebited"] != row["output"]
                            || settlement["hops"][j + 1]["amountInAfterTransferFee"] != delivered))
                    || (fee == 0 && !hop["intermediateTransferFee"].is_null())
                {
                    return Err(bad());
                }
            } else if fee > 0 {
                transfers.push(
                    json!({"hopIndex":j,"token":tokens[j+1],"amountDebited":row["output"],
                    "transferFee":fee.to_string(),"amountDelivered":delivered}),
                );
            }
        }
        if !out
            && (settlement.get("intermediateTransfers").is_some() || !transfers.is_empty())
            && settlement["intermediateTransfers"] != Value::Array(transfers)
        {
            return Err(bad());
        }
        start = end;
    }
    if start != legs.len()
        || evidence["actualInput"] != sold.to_string()
        || evidence["actualOutput"] != bought.to_string()
    {
        return Err(bad());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seal(quote: &mut Value) {
        let settlements = &quote["routeSettlements"];
        quote["routeSettlementHash"] = if quote["kind"] == "EXACT_OUT" {
            crate::exact_out::settlement_hash("plan", settlements)
        } else {
            crate::exact_in_settlement_hash("plan", settlements)
        }
        .unwrap()
        .into();
    }

    #[test]
    fn split_measurement_cannot_move_between_paths_with_equal_totals() {
        let mut quote =
            json!({"kind":"EXACT_IN","planHash":"plan","routes":[],"routeSettlements":[]});
        let mut evidence = json!({"sellToken":"A","buyToken":"B","actualInput":"10","actualOutput":"8",
            "routeIntermediateBalancesReconciled":true,"routePathEnds":[1,2],"routeLegs":[]});
        for (i, pool) in ["p", "q"].iter().enumerate() {
            quote["routes"]
                .as_array_mut()
                .unwrap()
                .push(json!({"amount_in":"5","amount_out":"4",
                "path":{"amount_in":"5","amount_out":"4","tokens":["A","B"],
                    "edges":[{"protocol":"cpmm","pool_id":pool,"to":"B"}]}}));
            quote["routeSettlements"]
                .as_array_mut()
                .unwrap()
                .push(json!({
                "routeIndex":i,"tokens":["A","B"],"amounts":["5","4"]}));
            evidence["routeLegs"]
                .as_array_mut()
                .unwrap()
                .push(json!({"protocol":"cpmm","poolId":pool,
                "sellToken":"A","buyToken":"B","input":"5","output":"4"}));
        }
        seal(&mut quote);
        verify_route_binding(&quote, &evidence).unwrap();
        for (path, value) in [
            ("/routeLegs", Value::Null),
            ("/routePathEnds", json!([2])),
            ("/routeLegs/0/poolId", json!("q")),
            ("/routeLegs/0/output", json!("5")),
            ("/routeLegs/1/buyToken", json!("C")),
            ("/routeIntermediateBalancesReconciled", json!(false)),
        ] {
            let mut changed = evidence.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert!(verify_route_binding(&quote, &changed).is_err(), "{path}");
        }
        quote["routeSettlements"][1]["amounts"][1] = "5".into();
        seal(&mut quote);
        assert!(verify_route_binding(&quote, &evidence).is_err());
    }

    #[test]
    fn native_two_hop_binds_the_receiving_vault_fee_to_gross_and_delivered_amounts() {
        let evidence = json!({"sellToken":"A","buyToken":"C","actualInput":"10","actualOutput":"5",
            "routeIntermediateBalancesReconciled":true,"routePathEnds":[2],"routeLegs":[
                {"protocol":"orca","poolId":"p","sellToken":"A","buyToken":"B","input":"10","output":"8","orcaTwoHop":"FIRST"},
                {"protocol":"orca","poolId":"q","sellToken":"B","buyToken":"C","input":"8","output":"5","orcaTwoHop":"SECOND","inputTransferFee":"1"}]});
        let path = json!({"amount_in":"10","amount_out":"5","tokens":["A","B","C"],"edges":[
            {"pool_id":"p","protocol":"orca","to":"B","orca_two_hop":true},
            {"pool_id":"q","protocol":"orca","to":"C"}]});
        let mut exact_out = path.clone();
        exact_out["amounts"] = json!(["10", "8", "5"]);
        for mut quote in [
            json!({"kind":"EXACT_OUT","planHash":"plan","routes":[exact_out],"routeSettlements":[{"routeIndex":0,"hops":[
                {"poolId":"p","tokenIn":"A","tokenOut":"B","amountIn":"10","amountDebited":"8",
                 "intermediateTransferFee":"1","amountDelivered":"7","nextHopInput":"7"},
                {"poolId":"q","tokenIn":"B","tokenOut":"C","amountIn":"8","amountInAfterTransferFee":"7","amountDelivered":"5"}]}]}),
            json!({"kind":"EXACT_IN","planHash":"plan","routes":[{"path":path,"amount_in":"10","amount_out":"5"}],
                "routeSettlements":[{"routeIndex":0,"tokens":["A","B","C"],"amounts":["10","8","5"],
                    "intermediateTransfers":[{"hopIndex":0,"token":"B","amountDebited":"8","transferFee":"1","amountDelivered":"7"}]}]}),
        ] {
            seal(&mut quote);
            verify_route_binding(&quote, &evidence).unwrap();
            let mut changed = evidence.clone();
            changed["routeLegs"][1]["inputTransferFee"] = "2".into();
            assert!(verify_route_binding(&quote, &changed).is_err());
            let key = if quote["kind"] == "EXACT_IN" {
                "intermediateTransfers"
            } else {
                "hops"
            };
            quote["routeSettlements"][0][key][0]["amountDelivered"] = "8".into();
            seal(&mut quote);
            assert!(verify_route_binding(&quote, &evidence).is_err());
        }
    }
}
