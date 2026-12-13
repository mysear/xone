//! Replay VM snapshots at the precise transaction boundary requested by the API.
use super::{json, post, Api, Observation, Rpc, StatusCode, Value, ROUTER, URI};
use xone_domain::Amount;

impl Observation {
    pub(super) fn read_balances(&self, method: &str, params: &Value) -> Value {
        let block = &self.branch["block"];
        let index = &self.branch["receipt"]["transactionIndex"];
        let next = usize::from_str_radix(&index.as_str().unwrap()[2..], 16).unwrap() + 1;
        let last = next == block["transactions"].as_array().unwrap().len();
        let trace = method == "debug_traceCall";
        assert_eq!(params.as_array().unwrap().len(), if trace { 3 } else { 2 });
        assert!(params[1] == json!({"blockHash":block["hash"],"requireCanonical":true}));
        let options = &params[2];
        let state = match (trace, last) {
            (true, _) if &options["txIndex"] == index => &self.branch["before"],
            (true, false) if options["txIndex"] == format!("0x{next:x}") => &self.branch["after"],
            (false, true) => &self.branch["after"],
            // A failed nonce check can cancel other outstanding reads. Reject
            // stale indices without poisoning the shared RPC fixture lock.
            _ => return Value::Null,
        };
        let amount = |key: &str| state[key].as_str().unwrap().parse::<Amount>().unwrap().0;
        let field = |key: &str| self.swap[key].as_str().unwrap();
        let payer = field("payer");
        let call = &params[0];
        if method == "eth_getBalance" || method == "eth_getTransactionCount" {
            assert!(call == payer);
            let key = if method == "eth_getBalance" {
                "native"
            } else {
                "nonce"
            };
            return json!(format!("0x{:x}", amount(key)));
        }
        if trace && options["tracer"] == "prestateTracer" {
            assert!(call == &json!({"to":payer,"gas":"0x5208"}));
            assert!(
                options["tracerConfig"]
                    == json!({"disableCode":true,"disableStorage":true,"includeEmpty":true})
            );
            let nonce = state["nonce"].as_str().unwrap().parse::<u64>().unwrap();
            return json!({(payer):{"nonce":nonce,"balance":format!("0x{:x}", amount("native"))}});
        }
        let sell = field("sellToken");
        let buy = field("buyToken");
        let allowance = format!("0xdd62ed3e{:0>64}{:0>64}", &payer[2..], &ROUTER[2..]);
        let (token, key) = if call["data"] == allowance {
            (sell, "allowance")
        } else {
            let (_, token, key) = [
                (payer, sell, "sell"),
                (field("recipient"), buy, "buy"),
                (field("pool"), sell, "poolSell"),
                (field("pool"), buy, "poolBuy"),
                (ROUTER, sell, "routerSell"),
                (ROUTER, buy, "routerBuy"),
            ]
            .into_iter()
            .find(|(owner, token, _)| {
                call["to"] == *token && call["data"] == format!("0x70a08231{:0>64}", &owner[2..])
            })
            .expect("unexpected balanceOf account");
            (token, key)
        };
        assert!(call["from"] == payer && call["to"] == token && call["gas"] == "0x30d40");
        let word = format!("0x{:064x}", amount(key));
        if trace {
            assert!(
                options["tracer"] == "callTracer"
                    && options["tracerConfig"] == json!({"onlyTopCall":true})
            );
            json!({"output":word})
        } else {
            json!(word)
        }
    }

    // Place the VM transaction between two unrelated transfers to require
    // txIndex=1 and txIndex=2. No block-end read can satisfy this control.
    fn surround_with_transfers(&mut self) {
        self.prepend_transfer();
        let block = &mut self.branch["block"];
        block["transactions"]
            .as_array_mut()
            .unwrap()
            .push(json!(format!("0x{}", "43".repeat(32))));
        let gas = u64::from_str_radix(&block["gasUsed"].as_str().unwrap()[2..], 16).unwrap();
        block["gasUsed"] = json!(format!("0x{:x}", gas + 21_000));
    }
}

async fn reject(api: &Api, rpc: &Rpc, observation: Observation, payload: &Value, fault: &str) {
    rpc.observe(Some(observation));
    let (http, body) = post(api, URI, payload, true).await;
    assert_eq!(http, StatusCode::UNPROCESSABLE_ENTITY, "{fault}");
    assert_eq!(body["error"], "EVM_NODE_RECEIPT_MISMATCH", "{fault}");
}

pub(super) async fn check(
    api: &Api,
    rpc: &Rpc,
    mut observation: Observation,
    base: &Value,
) -> Option<Value> {
    let payload = json!({"transactionHash":observation.hash, "checkBalances":true});
    let success = base["status"] == "SUCCESS";
    let mined = !base["receipt"].is_null();
    let mut expected = base.clone();
    if mined {
        observation.swap = base["swap"].clone();
        expected["balances"] = json!({
            "transactionIndex":"0", "afterPoint":"BLOCK_END",
            "before":observation.branch["before"], "after":observation.branch["after"],
            "allowanceBehavior":if success { "DECREMENTED" } else { "REVERTED_UNCHANGED" }
        });
    }
    rpc.observe(Some(observation.clone()));
    let (http, body) = post(api, URI, &payload, true).await;
    assert_eq!(http, StatusCode::OK, "checkBalances {:?}", body["error"]);
    assert!(body == expected, "receipt does not match VM balances");
    if !mined {
        return None;
    }

    let mut middle = observation.clone();
    middle.surround_with_transfers();
    let mut adjacent = expected.clone();
    adjacent["balances"]["transactionIndex"] = json!("1");
    adjacent["balances"]["afterPoint"] = json!("NEXT_TRANSACTION");
    rpc.observe(Some(middle.clone()));
    let (http, response) = post(api, URI, &payload, true).await;
    assert_eq!(http, StatusCode::OK);
    assert!(response == adjacent, "wrong adjacent transaction balances");
    middle.branch["after"] = middle.branch["before"].clone();
    reject(api, rpc, middle, &payload, "ignored txIndex").await;

    for (field, value) in observation.branch["after"].as_object().unwrap() {
        let mut corrupted = observation.clone();
        let changed = value.as_str().unwrap().parse::<Amount>().unwrap().0 + 1u64;
        corrupted.branch["after"][field.as_str()] = json!(changed.to_string());
        reject(api, rpc, corrupted, &payload, field).await;
    }
    if success {
        let mut approved = observation.clone();
        let remaining = &expected["balances"]["after"]["allowance"];
        approved.insert_approval(1, remaining);
        rpc.observe(Some(approved));
        let (http, response) = post(api, URI, &payload, true).await;
        assert_eq!(http, StatusCode::OK);
        assert!(response == expected, "matching Approval");
        let mut wrong = observation.clone();
        let changed = remaining.as_str().unwrap().parse::<u64>().unwrap() + 1;
        wrong.insert_approval(1, &json!(changed.to_string()));
        reject(api, rpc, wrong, &payload, "Approval amount").await;

        let maximum = Amount::from_be_bytes(&[0xff; 32]).unwrap().0.to_string();
        for point in ["before", "after"] {
            observation.branch[point]["allowance"] = json!(maximum);
            expected["balances"][point]["allowance"] = json!(maximum);
        }
        expected["balances"]["allowanceBehavior"] = json!("UNLIMITED_UNCHANGED");
        rpc.observe(Some(observation));
        let (http, response) = post(api, URI, &payload, true).await;
        assert_eq!(http, StatusCode::OK);
        assert!(response == expected, "preserved unlimited allowance");
    }
    Some(body)
}
