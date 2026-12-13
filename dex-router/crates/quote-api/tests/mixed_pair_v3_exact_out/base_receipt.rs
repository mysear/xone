//! Synthetic mined OP block using the signed transaction from the quote fixture.
use super::{address, base_deposit, sign_base_fixture, Api, BASE_TENANT};
use alloy_primitives::{keccak256, Bloom, BloomInput};
use alloy_rlp::{Encodable, Header};
use alloy_trie::root::ordered_trie_root_with_encoder;
use axum::{
    body::{to_bytes, Body},
    http::Request,
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tower::ServiceExt;
use xone_execution_preparation::op_packed_cost::{
    data_cost, decode_packed_attributes, DataFeeRule,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Case {
    Success,
    Reverted,
    Absent,
    WrongSignature,
    WrongTxRoot,
    WrongReceiptRoot,
    WrongFee,
    WrongTransfer,
    Reorg,
    Observer,
    WrongBinding,
    WrongCode,
    WrongDepositNonce,
    WrongHeaderDa,
    WrongReceiptDa,
    WrongDaScalar,
}

fn bytes(v: &Value) -> Vec<u8> {
    hex::decode(&v.as_str().unwrap()[2..]).unwrap()
}

fn list(fields: Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    Header {
        list: true,
        payload_length: fields.len(),
    }
    .encode(&mut out);
    out.extend(fields);
    out
}

fn root(wires: &[Vec<u8>]) -> String {
    let hash = ordered_trie_root_with_encoder(wires, |wire, out| out.extend_from_slice(wire));
    format!("{hash:#x}")
}

fn deposit_wire(tx: &Value) -> Vec<u8> {
    let mut fields = Vec::new();
    for k in ["sourceHash", "from", "to"] {
        bytes(&tx[k]).as_slice().encode(&mut fields);
    }
    for n in [0u64, 0, 1_000_000, 0] {
        n.encode(&mut fields);
    }
    bytes(&tx["input"]).as_slice().encode(&mut fields);
    let mut wire = vec![0x7e];
    wire.extend(list(fields));
    assert_eq!(tx["hash"], format!("{:#x}", keccak256(&wire)));
    wire
}

fn transfers(q: &Value, case: Case) -> Vec<Value> {
    let mut logs = vec![];
    if case == Case::Reverted {
        return logs;
    }
    let ctx = &q["executionBinding"];
    let signature = format!("{:#x}", keccak256(b"Transfer(address,address,uint256)"));
    let topic = |a: &Value| format!("0x{:0>64}", &a.as_str().unwrap()[2..]);
    for route in q["routes"].as_array().unwrap() {
        let path = if q["kind"] == "EXACT_OUT" {
            route
        } else {
            &route["path"]
        };
        let pool = &path["edges"][0]["pool_id"];
        for (token, from, to, amount) in [
            (&ctx["buyToken"], pool, &ctx["recipient"], "amount_out"),
            (&ctx["sellToken"], &ctx["caller"], pool, "amount_in"),
        ] {
            let n: u128 = route[amount].as_str().unwrap().parse().unwrap();
            logs.push(json!({"address":token,"topics":[signature, topic(from),topic(to)],
                "data":format!("0x{n:064x}"),"logIndex":format!("0x{:x}",logs.len()),"removed":false}));
        }
    }
    if case == Case::WrongTransfer {
        // Change the two legs but conserve their sum. Recommit the receipt and header.
        let index = usize::from(q["kind"] == "EXACT_IN");
        for i in [index, index + 2] {
            let n = u128::from_str_radix(&logs[i]["data"].as_str().unwrap()[2..], 16).unwrap();
            logs[i]["data"] = json!(format!("0x{:064x}", if i == index { n + 1 } else { n - 1 }));
        }
    }
    logs
}

fn receipt_wire(r: &mut Value) -> Vec<u8> {
    let mut bloom = Bloom::default();
    let mut encoded_logs = Vec::new();
    for log in r["logs"].as_array().unwrap() {
        let mut fields = Vec::new();
        let addr = bytes(&log["address"]);
        bloom.accrue(BloomInput::Raw(&addr));
        addr.as_slice().encode(&mut fields);
        let mut topics = Vec::new();
        for topic in log["topics"].as_array().unwrap() {
            let t = bytes(topic);
            bloom.accrue(BloomInput::Raw(&t));
            t.as_slice().encode(&mut topics);
        }
        fields.extend(list(topics));
        bytes(&log["data"]).as_slice().encode(&mut fields);
        encoded_logs.extend(list(fields));
    }
    r["logsBloom"] = json!(format!("0x{}", hex::encode(bloom.as_slice())));
    let number = |k: &str| u64::from_str_radix(&r[k].as_str().unwrap()[2..], 16).unwrap();
    let mut payload = Vec::new();
    number("status").encode(&mut payload);
    number("cumulativeGasUsed").encode(&mut payload);
    bloom.as_slice().encode(&mut payload);
    payload.extend(list(encoded_logs));
    if number("type") == 0x7e {
        number("depositNonce").encode(&mut payload);
        number("depositReceiptVersion").encode(&mut payload);
    }
    let mut wire = vec![u8::try_from(number("type")).unwrap()];
    wire.extend(list(payload));
    wire
}

fn commit_header(block: &mut Value) {
    let mut fields = Vec::new();
    for k in [
        "parentHash",
        "sha3Uncles",
        "miner",
        "stateRoot",
        "transactionsRoot",
        "receiptsRoot",
        "logsBloom",
        "difficulty",
        "number",
        "gasLimit",
        "gasUsed",
        "timestamp",
        "extraData",
        "mixHash",
        "nonce",
        "baseFeePerGas",
        "withdrawalsRoot",
        "blobGasUsed",
        "excessBlobGas",
        "parentBeaconBlockRoot",
        "requestsHash",
    ] {
        match k {
            "difficulty" | "number" | "gasLimit" | "gasUsed" | "timestamp" | "baseFeePerGas"
            | "blobGasUsed" | "excessBlobGas" => {
                u64::from_str_radix(&block[k].as_str().unwrap()[2..], 16)
                    .unwrap()
                    .encode(&mut fields)
            }
            _ => bytes(&block[k]).as_slice().encode(&mut fields),
        }
    }
    block["hash"] = json!(format!("{:#x}", keccak256(list(fields))));
}

fn mined(q: &Value, build: &Value, wire: &[u8], case: Case) -> (Value, Value, Vec<u8>, u64) {
    let snapshot = &q["snapshotRef"]["block"];
    let height = format!("0x{:x}", snapshot["number_or_slot"].as_u64().unwrap() + 1);
    let tx_hash = format!("{:#x}", keccak256(wire));
    let deposit = base_deposit(&Value::Null, &height);
    let raw = deposit_wire(&deposit);
    let input = bytes(&deposit["input"]);
    let params = decode_packed_attributes(&input).unwrap();
    let cost = data_cost(&params, DataFeeRule::Fjord, wire, wire.len()).unwrap();
    let l1: u64 = cost.l1_data_fee_native.to_string().parse().unwrap();
    // Jovian skips deposits and truncates each user transaction's size before scaling.
    let scalar = u16::from_be_bytes(input[176..178].try_into().unwrap());
    let da = cost.estimated_da_bytes_scaled.unwrap() / 1_000_000 * u64::from(scalar);
    assert!(da > 0);
    let reported = l1 + u64::from(case == Case::WrongFee);
    let mut receipts = json!([
        {"transactionHash":deposit["hash"],"transactionIndex":"0x0","type":"0x7e","status":"0x1",
         "depositNonce":"0x7","depositReceiptVersion":"0x1","gasUsed":"0xc350","cumulativeGasUsed":"0xc350",
         "from":deposit["from"],"to":deposit["to"],"contractAddress":null,"effectiveGasPrice":"0x0","logs":[]},
        {"transactionHash":tx_hash,"transactionIndex":"0x1","type":"0x2",
         "status":if case==Case::Reverted {"0x0"} else {"0x1"},
         "gasUsed":"0x493e0","cumulativeGasUsed":"0x55730","effectiveGasPrice":"0x7",
         "l1Fee":format!("0x{reported:x}"),"operatorFeeScalar":"0x1","operatorFeeConstant":"0x11",
         "l1GasUsed":format!("0x{:x}",cost.l1_gas_used),"l1GasPrice":"0x3e8","l1BlobBaseFee":"0x1",
         "l1BaseFeeScalar":"0xf4240","l1BlobBaseFeeScalar":"0x1",
         "daFootprintGasScalar":format!("0x{scalar:x}"),"blobGasUsed":format!("0x{da:x}"),
         "from":build["transaction"]["from"],"to":build["transaction"]["to"],"contractAddress":null,
         "logs":transfers(q,case)}
    ]);
    let receipt_root = root(&[
        receipt_wire(&mut receipts[0]),
        receipt_wire(&mut receipts[1]),
    ]);
    let zero = format!("0x{}", "00".repeat(32));
    let mut block = json!({
        "number":height,"parentHash":snapshot["hash"],"timestamp":format!("0x{:x}",snapshot["timestamp_ms"].as_u64().unwrap()/1000+2),
        "transactions":[deposit["hash"],tx_hash],"transactionsRoot":root(&[raw.clone(),wire.to_vec()]),
        "receiptsRoot":receipt_root,"stateRoot":format!("0x{}","ab".repeat(32)),
        "logsBloom":receipts[1]["logsBloom"],"gasLimit":"0x1c9c380","gasUsed":"0x55730","baseFeePerGas":"0x3",
        "miner":address(4),"difficulty":"0x0","mixHash":zero,"nonce":"0x0000000000000000",
        "sha3Uncles":format!("{:#x}",keccak256([0xc0u8])),"uncles":[],"withdrawals":[],"withdrawalsRoot":zero,
        "extraData":"0x0100000032000000060000000000000001","blobGasUsed":format!("0x{da:x}"),"excessBlobGas":"0x0",
        "parentBeaconBlockRoot":zero,"requestsHash":"0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
    });
    match case {
        Case::WrongTxRoot => block["transactionsRoot"] = json!(zero),
        Case::WrongReceiptRoot => block["receiptsRoot"] = json!(zero),
        Case::WrongDepositNonce => receipts[0]["depositNonce"] = json!("0x8"),
        Case::WrongHeaderDa => block["blobGasUsed"] = json!("0x0"),
        Case::WrongReceiptDa => receipts[1]["blobGasUsed"] = json!("0x0"),
        Case::WrongDaScalar => receipts[1]["daFootprintGasScalar"] = json!("0x2"),
        _ => {}
    }
    commit_header(&mut block);
    for receipt in receipts.as_array_mut().unwrap() {
        receipt["blockHash"] = block["hash"].clone();
        receipt["blockNumber"] = json!(height);
        let index = receipt["transactionIndex"].clone();
        let hash = receipt["transactionHash"].clone();
        for log in receipt["logs"].as_array_mut().unwrap() {
            log["transactionHash"] = hash.clone();
            log["transactionIndex"] = index.clone();
            log["blockHash"] = block["hash"].clone();
            log["blockNumber"] = json!(height);
        }
    }
    (block, receipts, raw, l1)
}

pub(super) async fn verify(
    api: &Api,
    q: &Value,
    runtime: &Value,
    build: &Value,
    key: &secp256k1::SecretKey,
) {
    use Case::*;
    let original = sign_base_fixture(key, build, 9, 600_000);
    for case in [
        Success,
        Reverted,
        Absent,
        WrongSignature,
        WrongTxRoot,
        WrongReceiptRoot,
        WrongFee,
        WrongTransfer,
        Reorg,
        Observer,
        WrongBinding,
        WrongCode,
        WrongDepositNonce,
        WrongHeaderDa,
        WrongReceiptDa,
        WrongDaScalar,
    ] {
        let mut wire = original.clone();
        if case == WrongSignature {
            *wire.last_mut().unwrap() ^= 1;
        }
        let (block, receipts, raw, l1) = mined(q, build, &wire, case);
        let mut body =
            json!({"transactionHash":block["transactions"][1],"binding":build["binding"]});
        if case == WrongBinding {
            body["binding"]["binding_hash"] = json!("ab".repeat(32));
        }

        // No baseline installed and no cached quote or prepared transaction.
        let mut fresh = Api::new((*api.config).clone()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let chain = &mut Arc::make_mut(&mut fresh.config).config.chains[0];
        chain.rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
        let genesis = format!("0x{}", "ab".repeat(32));
        chain.genesis_hash = genesis.clone();
        let target = build["transaction"]["to"].clone();
        let code = if case == WrongCode {
            json!("0x00")
        } else {
            runtime.clone()
        };
        let raw_tx = format!("0x{}", hex::encode(wire));
        let sensitive = raw_tx.clone();
        let raw_deposit = format!("0x{}", hex::encode(raw));
        let reads = Arc::new(AtomicUsize::new(0));
        let expected_block = block["hash"].clone();
        let stub = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| async move {
                let params = &request["params"];
                let result = match request["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x2105"),
                    "eth_getBlockByNumber" if params[0] == "0x0" => {
                        json!({"number":"0x0","hash":genesis})
                    }
                    "eth_getTransactionReceipt" => {
                        assert_eq!(params, &json!([block["transactions"][1]]));
                        if case == Absent {
                            Value::Null
                        } else {
                            receipts[1].clone()
                        }
                    }
                    "eth_getBlockByNumber" => {
                        assert_eq!(params, &json!([block["number"], false]));
                        let mut observed = block.clone();
                        if reads.fetch_add(1, Ordering::Relaxed) > 0 && case == Reorg {
                            observed["stateRoot"] = json!(format!("0x{}", "cd".repeat(32)));
                            commit_header(&mut observed);
                        }
                        observed
                    }
                    "eth_getBlockReceipts" => {
                        assert_eq!(params, &json!([block["hash"]]));
                        receipts
                    }
                    "eth_getRawTransactionByHash" if params[0] == block["transactions"][0] => {
                        json!(raw_deposit)
                    }
                    "eth_getRawTransactionByHash" => {
                        assert_eq!(params, &json!([block["transactions"][1]]));
                        json!(raw_tx)
                    }
                    "eth_getCode" => {
                        assert_eq!(
                            params,
                            &json!([target,{"blockHash":block["hash"],"requireCanonical":true}])
                        );
                        code
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        let token = if case == Observer {
            BASE_TENANT
        } else {
            fresh.config.token.as_str()
        };
        let response = fresh
            .handler()
            .oneshot(
                Request::post("/v1/transactions/base-split/receipt")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        server.abort();
        let status = response.status().as_u16();
        let value: Value =
            serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap())
                .unwrap();
        assert!(!value.to_string().contains(&sensitive[2..]));
        let (expected, error) = match case {
            Observer => (403, "TENANT_POLICY_DENIED"),
            WrongBinding => (422, "BASE_V3_SPLIT_BINDING_MISMATCH"),
            Reorg => (409, "SNAPSHOT_REORGED"),
            Success | Reverted | Absent => (200, ""),
            _ => (422, "EVM_NODE_RECEIPT_MISMATCH"),
        };
        assert_eq!(status, expected, "{case:?}: {}", value["error"]);
        if expected != 200 {
            assert_eq!(value["error"], error, "{case:?}");
            assert!(value["settlement"].is_null());
            continue;
        }
        assert_eq!(value["transactionHash"], body["transactionHash"]);
        assert_eq!(value["bindingHash"], build["bindingHash"]);
        assert_eq!(value["authority"], "NODE_OBSERVATION");
        assert_eq!(value["bindingSource"], "CALLER_SUPPLIED");
        for k in [
            "quoteVerified",
            "finalized",
            "submitted",
            "broadcast",
            "verified",
        ] {
            assert_eq!(value[k], false, "{k}");
        }
        let settlement = &value["settlement"];
        if case == Absent {
            assert_eq!(value["status"], "NOT_OBSERVED");
            assert!(settlement.is_null() && value["blockHash"].is_null());
            continue;
        }
        assert_eq!(value["blockHash"], expected_block);
        assert_eq!(settlement["gasUsed"], 300000);
        assert_eq!(settlement["feeModel"], "JOVIAN");
        let fees = &settlement["fees"];
        assert_eq!(fees["l1_data_fee"], l1.to_string());
        assert_eq!(fees["operator_fee"], "30000017");
        assert_eq!(fees["gross_charge"], (l1 + 32_100_017).to_string());
        if case == Success {
            assert_eq!(value["status"], "SUCCESS");
            assert_eq!(settlement["spent"], q["consumedIn"]);
            assert_eq!(settlement["received"], q["grossBuyAmount"]);
            assert_eq!(settlement["unspentLimit"], "0");
            assert_eq!(settlement["legs"].as_array().unwrap().len(), 2);
        } else {
            assert_eq!(value["status"], "REVERTED");
            assert_eq!(settlement["spent"], "0");
            assert_eq!(settlement["received"], "0");
            assert_eq!(settlement["unspentLimit"], build["binding"]["max_input"]);
            assert_eq!(settlement["legs"], json!([]));
        }
    }
    println!(
        "synthetic Base {}: empty-cache success, revert, absent and 13 rejected receipt cases",
        q["kind"]
    );
}
