//! Token state at the two transaction boundaries served by the HTTP fixture.
use super::Case;
use alloy_primitives::U256;
use serde_json::{json, Value};

pub(super) fn measured(amounts: &mut Value, row: &Value) {
    let before = &row["before"];
    let after = &row["after"];
    for (source, name) in [
        ("payerSell", "callerSell"),
        ("recipientBuy", "recipientBuy"),
    ] {
        amounts[format!("{name}Before")] = before[source].clone();
        amounts[format!("{name}After")] = after[source].clone();
    }
    let pair = |a: &Value, b: &Value| {
        json!({
            "sell":{"before":a["sell"],"after":b["sell"]},
            "buy":{"before":a["buy"],"after":b["buy"]}
        })
    };
    let mut pools = json!({});
    for (pool, start) in before["pools"].as_object().unwrap() {
        pools[pool] = pair(start, &after["pools"][pool]);
    }
    let behavior = if row["receipt"]["status"] == "0x1" {
        "DECREMENTED"
    } else {
        "REVERTED_UNCHANGED"
    };
    amounts["poolAudit"] = json!({
        "pools":pools,"executor":pair(&before["executor"],&after["executor"]),
        "allowance":{"before":before["allowance"],"after":after["allowance"],"behavior":behavior}
    });
}

pub(super) fn synthetic(q: &Value, case: Case) -> Value {
    let reverted = case == Case::Reverted;
    let reserve = U256::from(1) << 160usize;
    let point = |a: U256, b: U256| json!({"before":a.to_string(),"after":b.to_string()});
    let mut pools = json!({});
    for (i, route) in q["routes"].as_array().unwrap().iter().enumerate() {
        let path = if q["kind"] == "EXACT_OUT" {
            route
        } else {
            &route["path"]
        };
        let pool = path["edges"][0]["pool_id"].as_str().unwrap();
        let delta = |field: &str| {
            if reverted {
                U256::ZERO
            } else {
                U256::from_str_radix(route[field].as_str().unwrap(), 10).unwrap()
            }
        };
        // Preserve the combined transfer while miscrediting the two pools.
        let mut sell = reserve + delta("amount_in");
        if case == Case::WrongPoolBalance {
            if i == 0 {
                sell += U256::from(1);
            } else {
                sell -= U256::from(1);
            }
        }
        pools[pool] =
            json!({"sell":point(reserve,sell),"buy":point(reserve,reserve-delta("amount_out"))});
    }
    let dx = U256::from_str_radix(q["consumedIn"].as_str().unwrap(), 10).unwrap();
    let approved = if q["kind"] == "EXACT_OUT" {
        U256::from_str_radix(q["maxSellAmount"].as_str().unwrap(), 10).unwrap()
    } else {
        dx
    };
    let (start, end, behavior) = match case {
        Case::Reverted => (dx - U256::from(1), dx - U256::from(1), "REVERTED_UNCHANGED"),
        Case::Interior => (U256::MAX, U256::MAX, "UNLIMITED_UNCHANGED"),
        Case::PayerIsMiner => (U256::MAX, U256::MAX - dx, "DECREMENTED"),
        Case::WrongAllowance => (dx, dx, "DECREMENTED"),
        _ => (approved, approved - dx, "DECREMENTED"),
    };
    let executor = U256::from(31 + u64::from(case == Case::DifferentExecutor));
    json!({
        "pools":pools,
        "executor":{"sell":point(executor,executor),
            "buy":point(reserve,reserve+U256::from(u64::from(case == Case::WrongExecutor)))},
        "allowance":{"before":start.to_string(),"after":end.to_string(),"behavior":behavior}
    })
}

pub(super) fn token_call(
    call: &Value,
    ctx: &Value,
    target: &Value,
    amounts: &Value,
    before: bool,
) -> String {
    let caller = ctx["caller"].as_str().unwrap();
    assert_eq!(call["from"], caller);
    let data = call["data"].as_str().unwrap();
    let audit = &amounts["poolAudit"];
    let side = if before { "before" } else { "after" };
    let executor = target.as_str().unwrap();
    let value = if data.starts_with("0xdd62ed3e") {
        assert_eq!(call["to"], ctx["sellToken"]);
        assert_eq!(
            data,
            format!("0xdd62ed3e{:0>64}{:0>64}", &caller[2..], &executor[2..])
        );
        &audit["allowance"][side]
    } else {
        let owner = format!(
            "0x{}",
            data.strip_prefix("0x70a08231000000000000000000000000")
                .unwrap()
        );
        let token = if call["to"] == ctx["sellToken"] {
            "sell"
        } else {
            assert_eq!(call["to"], ctx["buyToken"]);
            "buy"
        };
        if token == "sell" && owner == caller {
            &amounts[if before {
                "callerSellBefore"
            } else {
                "callerSellAfter"
            }]
        } else if token == "buy" && ctx["recipient"] == owner {
            &amounts[if before {
                "recipientBuyBefore"
            } else {
                "recipientBuyAfter"
            }]
        } else if owner == executor {
            &audit["executor"][token][side]
        } else {
            &audit["pools"][owner][token][side]
        }
    };
    let n = U256::from_str_radix(value.as_str().unwrap(), 10).unwrap();
    format!("0x{n:064x}")
}
