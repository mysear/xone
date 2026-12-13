//! Independent local RPC instances share the VM transaction, not their
//! observation state. The parent and descendant headers are test controls.
use super::{json, post, Api, Observation, Rpc, StatusCode, Value, URI};
use std::collections::BTreeMap;

#[derive(Clone, Default)]
pub(super) struct History {
    headers: BTreeMap<String, Value>,
    finalized: Value,
    next: Option<Value>,
}

pub(super) fn height(obs: &Observation) -> u64 {
    u64::from_str_radix(&obs.branch["block"]["number"].as_str().unwrap()[2..], 16).unwrap()
}

impl History {
    pub(super) fn read(&mut self, params: &Value) -> Value {
        assert_eq!(params[1], false);
        let key = params[0].as_str().unwrap();
        if key == "finalized" {
            let result = self.finalized.clone();
            if let Some(next) = self.next.take() {
                self.finalized = next;
            }
            return result;
        }
        self.headers
            .get(key)
            .expect("unexpected block height")
            .clone()
    }

    fn at(&self, n: u64) -> Value {
        self.headers[&format!("0x{n:x}")].clone()
    }
}

pub(super) fn tagged(obs: &Observation, n: u64) -> Observation {
    let mut result = obs.clone();
    let tx = height(obs);
    let block = &obs.branch["block"];
    let hash = |h: u64| {
        if h == tx {
            block["hash"].clone()
        } else if h == tx - 1 {
            block["parentHash"].clone()
        } else {
            json!(format!("0x{h:064x}"))
        }
    };
    let history = &mut result.history;
    for h in tx - 3..=tx + 33 {
        let number = format!("0x{h:x}");
        history.headers.insert(
            number.clone(),
            json!({"number":number,"hash":hash(h),"parentHash":hash(h-1)}),
        );
    }
    history.finalized = history.at(n);
    result
}

fn matched(base: &Value) -> Value {
    let mut result = base.clone();
    result["witness"] = json!({"sources":2, "matched":true});
    result
}

fn checkpoint(base: &Value, lower: &Observation) -> Value {
    let mut result = matched(base);
    let tag = &lower.history.finalized;
    let n = u64::from_str_radix(&tag["number"].as_str().unwrap()[2..], 16).unwrap();
    result["finality"] = json!({
        "status":if n >= height(lower) { "COVERED" } else { "NOT_COVERED" },
        "blockNumber":n.to_string(), "blockHash":tag["hash"]
    });
    result
}

pub(super) async fn check(
    api: &Api,
    first: &Rpc,
    second: &Rpc,
    obs: &Observation,
    base: &Value,
    balances: Option<&Value>,
) -> Option<Value> {
    let mut payload = json!({"transactionHash":obs.hash, "checkWitness":true});
    first.observe(Some(obs.clone()));
    second.observe(Some(obs.clone()));
    let (status, body) = post(api, URI, &payload, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", body["error"]);
    assert!(body == matched(base), "dual observation mismatch");

    payload["checkFinality"] = json!(true);
    payload["checkBalances"] = json!(true);
    let expected = if let Some(checked) = balances {
        let mut full = obs.clone();
        full.swap = base["swap"].clone();
        let tx = height(obs);
        let covered = base["status"] == "SUCCESS";
        let low = tagged(&full, if covered { tx + 2 } else { tx - 2 });
        let high = tagged(&full, tx + 3);
        let target = checkpoint(checked, &low);
        let (a, b) = if covered { (low, high) } else { (high, low) };
        first.observe(Some(a));
        second.observe(Some(b));
        target
    } else {
        matched(base)
    };
    let (status, body) = post(api, URI, &payload, true).await;
    assert_eq!(status, StatusCode::OK, "{:?}", body["error"]);
    assert!(
        body == expected,
        "dual balances or finalized checkpoint mismatch"
    );
    balances.map(|_| body)
}

pub(super) async fn controls(
    single: &Api,
    api: &Api,
    first: &Rpc,
    second: &Rpc,
    obs: &Observation,
    base: &Value,
) {
    let mut request = json!({"transactionHash":obs.hash, "checkFinality":true});
    let (status, body) = post(api, URI, &request, true).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"], "INVALID_RECEIPT_REQUEST");
    request["checkWitness"] = json!(true);
    let (status, body) = post(single, URI, &request, true).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"], "PANCAKE_RECEIPT_WITNESS_CONFIG");

    let tx = height(obs);
    for distance in [0, 32] {
        let a = tagged(obs, tx + distance);
        let mut b = a.clone();
        if distance == 0 {
            b.history.next = Some(b.history.at(tx + 1));
        }
        first.observe(Some(a.clone()));
        second.observe(Some(b));
        let (status, body) = post(api, URI, &request, true).await;
        assert_eq!(
            status,
            StatusCode::OK,
            "span {distance} {:?}",
            body["error"]
        );
        assert!(body == checkpoint(base, &a), "span {distance}");
    }

    let faults = [
        "state",
        "index",
        "logs",
        "balance",
        "fork",
        "ancestor",
        "behind",
        "ahead",
        "height",
        "drift",
        "regression",
        "too far",
        "too far on witness",
    ];
    for fault in faults {
        let mut payload = request.clone();
        if matches!(fault, "state" | "index" | "logs" | "balance") {
            payload["checkFinality"] = json!(false);
        }
        let mut a = tagged(obs, tx + 2);
        let mut b = tagged(obs, tx + 3);
        let wrong = json!(format!("0x{}", "f3".repeat(32)));
        match fault {
            "state" => b.branch = Value::Null,
            "index" => b.prepend_transfer(),
            "logs" => b.insert_approval(1, &obs.branch["after"]["allowance"]),
            "balance" => {
                a.swap = base["swap"].clone();
                b.swap = a.swap.clone();
                payload["checkBalances"] = json!(true);
                // Both endpoints conserve balances, but disagree on the absolute values.
                for point in ["before", "after"] {
                    b.branch[point]["routerSell"] = json!("123456789");
                }
            }
            "fork" => {
                b = tagged(obs, tx + 2);
                b.history.finalized["hash"] = wrong.clone();
                b.history
                    .headers
                    .get_mut(&format!("0x{:x}", tx + 2))
                    .unwrap()["hash"] = wrong;
            }
            "ancestor" => {
                // Both sources agree at every height, but one parent link is broken.
                for node in [&mut a, &mut b] {
                    node.history
                        .headers
                        .get_mut(&format!("0x{:x}", tx + 1))
                        .unwrap()["parentHash"] = wrong.clone();
                }
            }
            "behind" => {
                a = tagged(obs, tx - 2);
                b = a.clone();
                for node in [&mut a, &mut b] {
                    node.history
                        .headers
                        .get_mut(&format!("0x{:x}", tx - 1))
                        .unwrap()["parentHash"] = wrong.clone();
                }
            }
            "ahead" => {
                b.history.finalized["parentHash"] = wrong.clone();
                b.history
                    .headers
                    .get_mut(&format!("0x{:x}", tx + 3))
                    .unwrap()["parentHash"] = wrong;
            }
            "height" => b.history.finalized["number"] = json!("0x01"),
            "drift" => {
                let mut changed = b.history.finalized.clone();
                changed["hash"] = wrong;
                b.history.next = Some(changed);
            }
            "regression" => b.history.next = Some(b.history.at(tx + 2)),
            "too far" => {
                a = tagged(obs, tx + 33);
                b = a.clone();
            }
            "too far on witness" => b = tagged(obs, tx + 33),
            _ => unreachable!(),
        }
        first.observe(Some(a));
        second.observe(Some(b));
        let (status, body) = post(api, URI, &payload, true).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{fault} {:?}",
            body["error"]
        );
        assert_eq!(
            body["error"], "EVM_NODE_RECEIPT_WITNESS_MISMATCH",
            "{fault}"
        );
    }
    eprintln!("Pancake dual RPC checked spans 0/32 and rejected {} disagreements plus 2 configuration errors",faults.len());
}
