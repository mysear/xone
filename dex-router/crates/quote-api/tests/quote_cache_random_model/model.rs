//! The oracle reads only the snapshots we submitted and the HTTP request.
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use xone_domain::{Pool, Snapshot};

fn address(id: u8) -> String {
    format!("0x{id:040x}")
}

pub(super) fn baseline() -> Snapshot {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    // A-C competes with A-B-C. A-D cannot occur in any simple route to C.
    let pairs = [
        (31, 33, "1000000"),
        (31, 32, "1100000"),
        (32, 33, "1100000"),
        (31, 34, "1000000"),
    ];
    for (pool, (a, b, reserve)) in bank.pools.iter_mut().zip(pairs) {
        pool.token0 = address(a);
        pool.token1 = address(b);
        pool.reserve0 = "1000000".parse().unwrap();
        pool.reserve1 = reserve.parse().unwrap();
    }
    super::bound_v2_snapshot::bind(&mut bank);
    bank
}

pub(super) fn toggle_scope(bank: &mut Snapshot) {
    if bank.pools.len() == 4 {
        let mut better = bank.pools[0].clone();
        better.pool_id = address(5);
        better.reserve1 = "1800000".parse().unwrap();
        bank.pools.push(better);
    } else {
        assert_eq!(bank.pools.len(), 5);
        bank.pools.pop();
    }
}

pub(super) fn request(out: bool, variant: usize) -> Value {
    let (sell, buy) = match variant {
        6 => (33, 31),
        8 => (31, 32),
        _ => (31, 33),
    };
    let mut body = json!({
        "chainKey": "evm:31337", "verification": "FAST",
        "kind": if out { "EXACT_OUT" } else { "EXACT_IN" },
        "sellToken": address(sell), "buyToken": address(buy),
        "caller": address(if variant == 4 { 53 } else { 51 }),
        "recipient": address(if variant == 5 { 54 } else { 52 }),
        "slippageBps": if variant == 2 { 200 } else { 50 },
        "constraints": { "maxHops": if variant == 3 { 1 } else { 2 } }
    });
    if variant == 7 {
        body["constraints"]["allowSources"] = json!(["local-amm"]);
    }
    if out {
        body["maxSellAmount"] = "100000".into();
    }
    body[if out { "buyAmount" } else { "sellAmount" }] =
        if variant == 1 { "1200" } else { "1000" }.into();
    body
}

// Traverse from the known amount: forward for ExactIn, backwards for ExactOut.
// All fixture reserves and amounts are small enough for u128 intermediates.
fn step<'a>(pool: &'a Pool, token: &str, amount: u128, out: bool) -> Option<(&'a str, u128)> {
    let (next, here, there) = if token == pool.token0 {
        (&pool.token1, &pool.reserve0, &pool.reserve1)
    } else if token == pool.token1 {
        (&pool.token0, &pool.reserve1, &pool.reserve0)
    } else {
        return None;
    };
    let here = here.0.to_string().parse::<u128>().unwrap();
    let there = there.0.to_string().parse::<u128>().unwrap();
    let scale = u128::from(pool.fee_denominator);
    let net = scale - u128::from(pool.fee_numerator);
    let result = if out {
        // Router02 getAmountIn adds one even for an exact division.
        there * amount * scale / ((here - amount) * net) + 1
    } else {
        there * amount * net / (here * scale + amount * net)
    };
    Some((next, result))
}

fn best(bank: &Snapshot, body: &Value, out: bool, amount: u128) -> u128 {
    let sell = body["sellToken"].as_str().unwrap();
    let buy = body["buyToken"].as_str().unwrap();
    let (start, end) = if out { (buy, sell) } else { (sell, buy) };
    let mut values = Vec::new();
    for first in &bank.pools {
        let Some((mid, value)) = step(first, start, amount, out) else {
            continue;
        };
        if mid == end {
            values.push(value);
        } else if body["constraints"]["maxHops"] == 2 {
            for second in &bank.pools {
                if let Some((dest, result)) = step(second, mid, value, out) {
                    if dest == end {
                        values.push(result);
                    }
                }
            }
        }
    }
    if out {
        values.into_iter().min()
    } else {
        values.into_iter().max()
    }
    .unwrap()
}

// The fixture's compact JSON uses sorted keys and no HTML-sensitive characters.
fn digest(value: &Value) -> String {
    hex::encode(Sha256::digest(serde_json::to_vec(value).unwrap()))
}

fn check_identity(bank: &Snapshot, body: &Value, q: &Value, out: bool) {
    let reference = json!(bank.reference);
    assert_eq!(q["snapshotRef"], reference);
    assert_eq!(q["quoteViewId"], digest(&reference));
    assert_eq!(q["onlineGeneration"], bank.reference.online_generation);
    assert_eq!(q["scopeHash"], bank.reference.scope_hash);
    assert_eq!(
        q["validity"]["canonicalEpoch"],
        bank.reference.canonical_epoch
    );
    let binding = &q["executionBinding"];
    for key in ["chainKey", "sellToken", "buyToken", "caller", "recipient"] {
        assert_eq!(binding[key], body[key], "{key}");
    }
    for key in [
        "planHash",
        "requestHash",
        "quoteViewId",
        "consumedIn",
        "grossBuyAmount",
        "minBuyAmount",
    ] {
        assert_eq!(binding[key], q[key], "{key}");
    }
    assert_eq!(binding["expiresAtMs"], q["validity"]["expiresAtMs"]);
    assert_eq!(q["executionBindingHash"], digest(binding));
    // Independently verify the published FAST commitments against the original
    // request, including fields that do not appear in the execution binding.
    // Deserialize/re-serialize order follows the public Rust request structs.
    let request = if out {
        json!({
            "chainKey": body["chainKey"], "kind": body["kind"],
            "sellToken": body["sellToken"], "buyToken": body["buyToken"],
            "buyAmount": body["buyAmount"], "maxSellAmount": body["maxSellAmount"],
            "caller": body["caller"], "recipient": body["recipient"],
            "slippageBps": body["slippageBps"], "verification": body["verification"],
            "constraints": body["constraints"]
        })
    } else {
        json!({
            "chainKey": body["chainKey"], "kind": body["kind"],
            "sellToken": body["sellToken"], "buyToken": body["buyToken"],
            "sellAmount": body["sellAmount"], "caller": body["caller"],
            "recipient": body["recipient"], "slippageBps": body["slippageBps"],
            "verification": body["verification"], "constraints": body["constraints"]
        })
    };
    let request_hash = digest(&json!({
        "request": request, "view_id": q["quoteViewId"],
        "policy": q["economicPolicyHash"], "engine": q["engineVersion"],
        "candidate_search": q["quality"]["candidateSearch"]["strategy"],
        "search_policy_hash": q["searchPolicyHash"]
    }));
    assert_eq!(q["requestHash"], request_hash, "{body}");
    let mut id = json!({
        "request_hash": request_hash, "plan_hash": q["planHash"],
        "execution_binding_hash": q["executionBindingHash"],
        "expires": q["validity"]["expiresAtMs"]
    });
    if let Some(settlement) = q.get("routeSettlementHash") {
        id["route_settlement_hash"] = settlement.clone();
    }
    let prefix = if out { "xo-" } else { "" };
    assert_eq!(q["quoteId"], format!("{prefix}{}", digest(&id)));
}

pub(super) fn check(bank: &Snapshot, body: &Value, q: &Value) {
    assert_eq!(q["kind"], body["kind"]);
    assert_eq!(q["chainKey"], body["chainKey"]);
    let out = body["kind"] == "EXACT_OUT";
    let key = if out { "buyAmount" } else { "sellAmount" };
    assert_eq!(q[key], body[key]);
    let amount = body[key].as_str().unwrap().parse::<u128>().unwrap();
    let expected = best(bank, body, out, amount);
    let slip = u128::from(body["slippageBps"].as_u64().unwrap());
    assert_eq!(q["routes"].as_array().unwrap().len(), 1);
    let hops = q["executionBinding"]["steps"].as_array().unwrap().len();
    assert!((1..=body["constraints"]["maxHops"].as_u64().unwrap()).contains(&(hops as u64)));
    if out {
        assert_eq!(q["requiredSellAmount"], expected.to_string(), "{body}");
        assert_eq!(q["consumedIn"], q["requiredSellAmount"]);
        assert_eq!(q["grossBuyAmount"], body[key]);
        assert_eq!(q["minBuyAmount"], body[key]);
        assert_eq!(q["inputBudget"], body["maxSellAmount"]);
        let budget = body["maxSellAmount"]
            .as_str()
            .unwrap()
            .parse::<u128>()
            .unwrap();
        let cap = (expected * (10000 + slip)).div_ceil(10000).min(budget);
        assert_eq!(q["maxSellAmount"], cap.to_string());
    } else {
        assert_eq!(q["consumedIn"], body[key]);
        assert_eq!(q["grossBuyAmount"], expected.to_string(), "{body}");
        assert_eq!(
            q["minBuyAmount"],
            (expected * (10000 - slip) / 10000).to_string()
        );
    }
    check_identity(bank, body, q, out);
}
