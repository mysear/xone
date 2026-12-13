//! Exercise the HTTP boundary with controlled OP oracle responses. Rebuild
//! the unsigned envelope independently of the preparation crate's encoder.
use super::*;
use alloy_primitives::keccak256;
use alloy_rlp::{Encodable, Header};

const GAS: u64 = 500_000;
const PRICE: u64 = 3_000_000_000;
const PRIORITY: u64 = 1_000_000_000;
const TOTAL: u64 = GAS * PRICE + 2_003 + 307;

fn budget(limit: u64) -> Value {
    let mut request = fees();
    request["max_network_fee"] = limit.to_string().into();
    request
}

fn unsigned(chain_id: u64, data: &str) -> String {
    let mut fields = Vec::new();
    for value in [chain_id, 1, PRIORITY, PRICE, GAS] {
        value.encode(&mut fields);
    }
    hex::decode(&EXECUTOR[2..])
        .unwrap()
        .as_slice()
        .encode(&mut fields);
    0u64.encode(&mut fields);
    hex::decode(&data[2..])
        .unwrap()
        .as_slice()
        .encode(&mut fields);
    fields.push(0xc0);
    let mut envelope = vec![2];
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut envelope);
    envelope.extend(fields);
    format!("0x{}", hex::encode(envelope))
}

fn oracle_calls(wire: &str) -> Vec<String> {
    let selector = |name: &str| hex::encode(&keccak256(name.as_bytes())[..4]);
    let payload = &wire[2..];
    let size = payload.len() / 2;
    let width = payload.len().div_ceil(64) * 64;
    vec![
        format!(
            "0x{}{:064x}{size:064x}{payload:0<width$}",
            selector("getL1Fee(bytes)"),
            32
        ),
        format!("0x{}{size:064x}", selector("getL1FeeUpperBound(uint256)")),
        format!("0x{}{GAS:064x}", selector("getOperatorFee(uint256)")),
    ]
}

fn check_commitments(response: &Value) {
    for (mut obj, key) in [
        (response.clone(), "preparationHash"),
        (response["component"].clone(), "preparation_hash"),
    ] {
        let digest = obj.as_object_mut().unwrap().remove(key).unwrap();
        assert_eq!(digest, hash(&obj).unwrap());
    }
    assert_eq!(
        response["component"]["funding_observation_hash"],
        hash(&response["fundingObservation"]).unwrap()
    );
    for flag in [
        "signed",
        "submitted",
        "productionReady",
        "chainFeesComplete",
        "independentExecutionVerified",
    ] {
        assert_eq!(response[flag], false);
    }
    assert!(response.get("rpcObservations").is_none());
}

fn check_reserve(response: &Value) {
    let expected = json!({
        "execution_reserve":(GAS*PRICE).to_string(), "l1_data_fee":"1001",
        "l1_fee_upper_bound":"2003", "operator_fee":"307","total_reserve":TOTAL.to_string(),
        "oracle_code_sha256":digest(&[0x60,6]),"fee_context_hash":hash(&response["feeContext"]).unwrap()
    });
    assert_eq!(response["maxNetworkFee"], TOTAL.to_string());
    assert_eq!(response["opFees"], expected);
    assert_eq!(response["component"]["op_fees"], expected);
}

#[tokio::test]
async fn both_rollups_bind_fee_calls_to_the_complete_type_two_envelope() {
    for (chain, chain_id) in [("evm:8453", 8453), ("evm:10", 10)] {
        let (api, node, server) = rollup_node::start(chain).await;
        let catalog = options(&api, &api.config.token, true).await;
        node.lock().unwrap().native = TOTAL;
        let [a, b] = rollup_node::tokens(chain);
        for (sell, buy) in [(a, b), (b, a)] {
            for exact_out in [false, true] {
                let q = quote(&api, chain, sell, buy, exact_out).await;
                let id = q["quoteId"].as_str().unwrap();
                let spend = q["consumedIn"].as_str().unwrap().parse::<u64>().unwrap();
                let receive = q["grossBuyAmount"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                node.lock().unwrap().allowance = spend;
                let (status, ready) = prepare(&api, id, true, &budget(TOTAL)).await;
                assert_eq!(status, StatusCode::OK, "{chain} {:?}", ready["error"]);
                assert_eq!(ready["ready"], true);
                assert_eq!(ready["planHash"], q["planHash"]);
                assert_eq!(ready["callerApproval"]["requiredInput"], q["consumedIn"]);
                assert_eq!(
                    ready["fundingObservation"]["native_balance"],
                    TOTAL.to_string()
                );
                assert_eq!(ready["feeContext"]["max_network_fee"], TOTAL.to_string());
                check_commitments(&ready);
                check_reserve(&ready);
                let deadline = (q["validity"]["expiresAtMs"].as_u64().unwrap() - 1) / 1000;
                let data = format!(
                    "0x8fa8cf48{}{}{}{}{spend:064x}{receive:064x}{deadline:064x}",
                    address_word(PAIR),
                    address_word(sell),
                    address_word(buy),
                    address_word(RECIPIENT)
                );
                let wire = unsigned(chain_id, &data);
                assert_eq!(ready["transaction"]["data"], data);
                assert_eq!(ready["unsignedTransaction"], wire);
                assert_eq!(ready["component"]["unsigned_transaction"], wire);
                if b == USDC {
                    use rollup_node::ProxyFault::*;
                    for (fault, error) in [
                        (Pointer, "EVM_RPC_CONTRACT_IDENTITY"),
                        (Padding, "EVM_RPC_CONTRACT_IDENTITY"),
                        (Code, "EVM_RPC_CODE_CHANGED"),
                        (UnpinnedStorage, "EVM_RPC_HASH_SELECTOR_IGNORED"),
                        (UnpinnedCode, "EVM_RPC_HASH_SELECTOR_IGNORED"),
                    ] {
                        node.lock().unwrap().proxy_fault = Some(fault);
                        let (status, rejected) = prepare(&api, id, true, &budget(TOTAL)).await;
                        assert!(!status.is_success());
                        assert_eq!(rejected["error"], error);
                        assert!(rejected["unsignedTransaction"].is_null());
                        assert!(rejected["transaction"].is_null());
                    }
                    node.lock().unwrap().proxy_fault = None;
                }
                if std::env::var_os("XONE_DIRECT_V2_FIXTURE_DIR").is_some() {
                    node.lock().unwrap().allowance = spend - 1;
                    let (status, blocked) = prepare(&api, id, true, &budget(TOTAL)).await;
                    assert_eq!(status, StatusCode::OK);
                    assert_eq!(blocked["blockers"], json!(["EVM_APPROVAL_REQUIRED"]));
                    export_frontend(&catalog, &q, &budget(TOTAL), &ready, &blocked);
                }
                let mut n = node.lock().unwrap();
                assert_eq!(n.swaps.len(), 1);
                assert_eq!(n.swaps.pop().unwrap()["data"], data);
                assert_eq!(std::mem::take(&mut n.oracle), oracle_calls(&wire));
            }
        }
        server.abort();
    }
}

#[tokio::test]
async fn rollup_fee_and_state_failures_never_release_a_transaction() {
    for chain in ["evm:8453", "evm:10"] {
        let (api, node, server) = rollup_node::start(chain).await;
        let [sell, buy] = rollup_node::tokens(chain);
        let q = quote(&api, chain, sell, buy, true).await;
        let id = q["quoteId"].as_str().unwrap();
        let spend = q["consumedIn"].as_str().unwrap().parse::<u64>().unwrap();
        for (error, calls) in [
            ("PREPARATION_EVM_FEE_BUDGET", 3),
            ("EVM_RPC_CODE_CHANGED", 0),
            ("QUOTE_STATE_CHANGED", 0),
            ("EVM_RPC_L1_FEE_BOUND", 3),
        ] {
            {
                let mut n = node.lock().unwrap();
                n.bad_code = error == "EVM_RPC_CODE_CHANGED";
                n.changed_fee = error == "QUOTE_STATE_CHANGED";
                n.low_bound = error == "EVM_RPC_L1_FEE_BOUND";
            }
            let limit = if error == "PREPARATION_EVM_FEE_BUDGET" {
                TOTAL - 1
            } else {
                TOTAL
            };
            let (status, result) = prepare(&api, id, true, &budget(limit)).await;
            assert!(!status.is_success());
            assert_eq!(result["error"], error);
            assert!(result["unsignedTransaction"].is_null() && result["transaction"].is_null());
            let mut n = node.lock().unwrap();
            assert!(n.swaps.is_empty());
            assert_eq!(std::mem::take(&mut n.oracle).len(), calls);
        }
        for (blocker, native, allowance, calls) in [
            ("INSUFFICIENT_EVM_FEE_BALANCE", TOTAL - 1, spend, 3),
            ("EVM_APPROVAL_REQUIRED", TOTAL, spend - 1, 0),
        ] {
            {
                let mut n = node.lock().unwrap();
                n.low_bound = false;
                n.native = native;
                n.allowance = allowance;
            }
            let (status, result) = prepare(&api, id, true, &budget(TOTAL)).await;
            assert_eq!(status, StatusCode::OK, "{:?}", result["error"]);
            assert_eq!(result["ready"], false);
            assert_eq!(result["blockers"], json!([blocker]));
            check_commitments(&result);
            assert!(result["transaction"].is_null() && result["unsignedTransaction"].is_null());
            for key in ["transaction", "rpc_transaction", "unsigned_transaction"] {
                assert_eq!(result["component"].get(key), Some(&Value::Null));
            }
            let mut n = node.lock().unwrap();
            assert!(n.swaps.is_empty());
            assert_eq!(std::mem::take(&mut n.oracle).len(), calls);
            if calls == 3 {
                check_reserve(&result);
            } else {
                assert!(result["opFees"].is_null());
            }
        }
        server.abort();
    }
}
