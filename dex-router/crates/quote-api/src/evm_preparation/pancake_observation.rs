//! Serve actual local VM receipts to the hash-only API. Never export the
//! request wire, raw provider replies or signature material.
use super::{pancake_rpc::Rpc, post, Api, Pool, StatusCode};
use serde_json::{json, Value};
use xone_execution_plan::pancake_v3::{GENESIS, ROUTER};

#[path = "pancake_balances.rs"]
mod balances;
#[path = "pancake_registered.rs"]
mod registered;
#[path = "pancake_tracked.rs"]
mod tracked;
pub(super) use registered::Registrations;
#[path = "pancake_witness.rs"]
mod witness;

const URI: &str = "/v1/transactions/pancake-v3/receipt";

#[derive(Clone, Default)]
pub(super) struct Observation {
    hash: Value,
    wire: Value,
    branch: Value,
    swap: Value,
    previous: Value,
    blocks: usize,
    receipts: usize,
    change_block: bool,
    change_receipt: bool,
    history: witness::History,
}

impl Observation {
    fn new(case: &Value, branch: &Value) -> Self {
        Self {
            hash: case["transactionHash"].clone(),
            wire: case["signedTransaction"].clone(),
            branch: branch.clone(),
            ..Self::default()
        }
    }

    // Derived controls are kept separate from the four unmodified VM exports.
    fn prepend_transfer(&mut self) {
        let branch = &mut self.branch;
        let hash = format!("0x{}", "42".repeat(32));
        branch["block"]["transactions"]
            .as_array_mut()
            .unwrap()
            .insert(0, json!(hash));
        let gas = branch["receipt"]["gasUsed"].as_str().unwrap();
        let total = u64::from_str_radix(&gas[2..], 16).unwrap() + 21_000;
        branch["block"]["gasUsed"] = json!(format!("0x{total:x}"));
        branch["receipt"]["cumulativeGasUsed"] = json!(format!("0x{total:x}"));
        branch["transaction"]["transactionIndex"] = json!("0x1");
        branch["receipt"]["transactionIndex"] = json!("0x1");
        for log in branch["receipt"]["logs"].as_array_mut().unwrap() {
            log["transactionIndex"] = json!("0x1");
        }
        self.previous = json!({
            "transactionHash":hash,"transactionIndex":"0x0",
            "blockHash":branch["block"]["hash"],"blockNumber":branch["block"]["number"],
            "gasUsed":"0x5208","cumulativeGasUsed":"0x5208"
        });
    }

    fn insert_approval(&mut self, index: usize, remaining: &Value) {
        let logs = self.branch["receipt"]["logs"].as_array_mut().unwrap();
        let mut approval = logs[1].clone();
        let sig = alloy_primitives::keccak256("Approval(address,address,uint256)");
        approval["topics"][0] = json!(format!("{sig:#x}"));
        approval["topics"][2] = json!(format!("0x{:0>64}", &ROUTER[2..]));
        let amount = remaining.as_str().unwrap().parse::<u64>().unwrap();
        approval["data"] = json!(format!("0x{amount:064x}"));
        logs.insert(index, approval);
        for (i, log) in logs.iter_mut().enumerate() {
            log["logIndex"] = json!(format!("0x{i:x}"));
        }
    }

    pub(super) fn read(&mut self, method: &str, params: &Value) -> Value {
        let block = &self.branch["block"];
        let by_hash = params == &json!([self.hash]);
        match method {
            "eth_chainId" => json!("0x38"),
            "eth_getBlockByNumber" if params == &json!(["0x0", false]) => {
                json!({"number":"0x0","hash":GENESIS})
            }
            "eth_getBlockByNumber" if params == &json!([block["number"], false]) => {
                self.blocks += 1;
                if self.change_block && self.blocks > 1 {
                    return Value::Null;
                }
                block.clone()
            }
            "eth_getBlockByNumber" => self.history.read(params),
            "eth_getTransactionByHash" if by_hash => self.branch["transaction"].clone(),
            "eth_getTransactionReceipt"
                if !self.previous.is_null() && params == &json!([block["transactions"][0]]) =>
            {
                self.previous.clone()
            }
            "eth_getTransactionReceipt" if by_hash => {
                self.receipts += 1;
                if self.change_receipt && self.receipts > 1 {
                    return Value::Null;
                }
                self.branch["receipt"].clone()
            }
            "eth_getRawTransactionByHash" if by_hash => self.wire.clone(),
            "eth_getBalance" | "eth_getTransactionCount" | "eth_call" | "debug_traceCall" => {
                self.read_balances(method, params)
            }
            "eth_getCode" => {
                assert_eq!(
                    params[1],
                    json!({"blockHash":block["hash"],"requireCanonical":true})
                );
                self.branch["code"][params[0].as_str().unwrap()].clone()
            }
            _ => panic!("unexpected receipt RPC method or arguments: {method}"),
        }
    }
}

fn expected(pool: &Pool, case: &Value, row: &Value, status: &str) -> Value {
    let p = &case["prepared"];
    let context = &p["binding"]["context"];
    let fees = &p["feeContext"];
    let mut body = json!({
        "chainKey":"evm:56","transactionHash":case["transactionHash"],"status":status,
        "authority":"NODE_OBSERVATION","independentExecutionVerified":false,
        "productionReady":false,"swap":null,"receipt":null,
    });
    if status == "NOT_OBSERVED" {
        return body;
    }
    body["swap"] = json!({
        "kind":case["quote"]["kind"],"payer":context["caller"],"recipient":case["recipient"],
        "pool":pool.pool_id,"sellToken":context["sell_token"],"buyToken":context["buy_token"],
        "feeTier":pool.fee_numerator.to_string(),"inputLimit":p["inputLimit"],
        "outputLimit":case["quote"]["minBuyAmount"],
        "deadline":(context["deadline_ms"].as_u64().unwrap()/1000).to_string(),
        "nonce":fees["nonce"],"gasLimit":fees["gas_limit"],"maxFeePerGas":fees["max_fee_per_gas"],
        "maxPriorityFeePerGas":fees["max_priority_fee_per_gas"]
    });
    if status == "PENDING" {
        return body;
    }
    let success = status == "SUCCESS";
    let receipt = &row[if success { "mined" } else { "reverted" }]["receipt"];
    let decimal = |key: &str| {
        let s = receipt[key].as_str().unwrap().strip_prefix("0x").unwrap();
        u64::from_str_radix(s, 16).unwrap().to_string()
    };
    body["receipt"] = json!({
        "blockHash":receipt["blockHash"],"blockNumber":decimal("blockNumber"),
        "gasUsed":row[if success {"gasUsed"} else {"revertGasUsed"}],
        "effectiveGasPrice":decimal("effectiveGasPrice"),
        "networkFee":row[if success {"fee"} else {"revertFee"}],
        "spent":if success {row["spent"].clone()} else {json!("0")},
        "received":if success {row["received"].clone()} else {json!("0")}
    });
    body
}

pub(super) async fn check(
    api: &Api,
    rpc: &Rpc,
    second: &Rpc,
    pool: &Pool,
    report: &Value,
    cases: &[Value],
    registrations: Registrations,
) {
    let mut export = Vec::new();
    let mut checked = Vec::new();
    let mut witnessed = Vec::new();
    let mut dual = api.clone();
    std::sync::Arc::make_mut(&mut dual.config)
        .config
        .api
        .pancake_receipt_witness_rpc = second.url.clone();
    let mut rejected = 0;
    for (index, (case, row)) in cases
        .iter()
        .zip(report["results"].as_array().unwrap())
        .enumerate()
    {
        let payload = json!({"transactionHash":case["transactionHash"]});
        assert_eq!(
            post(api, URI, &payload, false).await.0,
            StatusCode::UNAUTHORIZED
        );
        for status in ["NOT_OBSERVED", "PENDING", "SUCCESS", "REVERTED"] {
            let mut observation = Observation::new(
                case,
                &row[if status == "REVERTED" {
                    "reverted"
                } else {
                    "mined"
                }],
            );
            if status == "NOT_OBSERVED" {
                observation.branch = Value::Null;
            } else if status == "PENDING" {
                observation.branch["receipt"] = Value::Null;
                for key in ["blockHash", "blockNumber", "transactionIndex"] {
                    observation.branch["transaction"][key] = Value::Null;
                }
            }
            let expected = expected(pool, case, row, status);
            let response = balances::check(api, rpc, observation.clone(), &expected).await;
            if index == 0 && status == "SUCCESS" {
                witness::controls(api, &dual, rpc, second, &observation, &expected).await;
            }
            if let Some(result) = witness::check(
                &dual,
                rpc,
                second,
                &observation,
                &expected,
                response.as_ref(),
            )
            .await
            {
                witnessed.push(result);
            }
            if let Some(response) = response {
                checked.push(response);
            }
            rpc.observe(Some(observation));
            let (http, body) = post(api, URI, &payload, true).await;
            assert_eq!(http, StatusCode::OK, "{status} {:?}", body["error"]);
            assert!(
                body == expected,
                "{status} receipt fields do not match the VM"
            );
            export.push(body);
        }
        for control in [
            "second transaction",
            "approval before transfer",
            "approval after transfer",
        ] {
            let mut observation = Observation::new(case, &row["mined"]);
            match control {
                "second transaction" => observation.prepend_transfer(),
                "approval before transfer" => observation.insert_approval(1, &row["remaining"]),
                "approval after transfer" => observation.insert_approval(2, &row["remaining"]),
                _ => unreachable!(),
            }
            rpc.observe(Some(observation));
            let (http, body) = post(api, URI, &payload, true).await;
            assert_eq!(http, StatusCode::OK, "{control}");
            assert!(body == expected(pool, case, row, "SUCCESS"), "{control}");
        }
        for fault in [
            "understated last gas",
            "previous cumulative gas",
            "previous block hash",
            "previous transaction hash",
            "previous index",
            "approval owner",
            "approval spender",
            "approval token",
            "extra approval",
            "wrong wire",
            "other signed transaction",
            "transaction absent from block",
            "duplicate transaction in block",
            "wrong payer",
            "wrong token",
            "wrong router",
            "wrong pool",
            "wrong amount",
            "wrong swap emitter",
            "revert with logs",
            "removed log",
            "wrong fee",
            "reorg",
            "receipt disappeared",
        ] {
            let mut observation = Observation::new(case, &row["mined"]);
            if fault.starts_with("previous ") {
                observation.prepend_transfer();
            }
            if fault.starts_with("approval ") || fault == "extra approval" {
                observation.insert_approval(2, &row["remaining"]);
            }
            let branch = &mut observation.branch;
            match fault {
                "understated last gas" => {
                    let gas = row["gasUsed"].as_str().unwrap().parse::<u64>().unwrap() - 1;
                    branch["receipt"]["gasUsed"] = json!(format!("0x{gas:x}"));
                    branch["receipt"]["cumulativeGasUsed"] = json!(format!("0x{gas:x}"));
                }
                "previous cumulative gas" => {
                    observation.previous["cumulativeGasUsed"] = json!("0x5209")
                }
                "previous block hash" => {
                    observation.previous["blockHash"] = case["transactionHash"].clone()
                }
                "previous transaction hash" => {
                    observation.previous["transactionHash"] = case["transactionHash"].clone()
                }
                "previous index" => observation.previous["transactionIndex"] = json!("0x1"),
                "approval owner" => {
                    branch["receipt"]["logs"][2]["topics"][1] = json!(format!("0x{:064x}", 1))
                }
                "approval spender" => {
                    branch["receipt"]["logs"][2]["topics"][2] = json!(format!("0x{:064x}", 1))
                }
                "approval token" => branch["receipt"]["logs"][2]["address"] = json!(ROUTER),
                "extra approval" => observation.insert_approval(1, &row["remaining"]),
                "wrong wire" => observation.wire = json!("0x02"),
                "other signed transaction" => {
                    observation.wire = cases[(index + 1) % cases.len()]["signedTransaction"].clone()
                }
                "transaction absent from block" => branch["block"]["transactions"] = json!([]),
                "duplicate transaction in block" => branch["block"]["transactions"]
                    .as_array_mut()
                    .unwrap()
                    .push(case["transactionHash"].clone()),
                "wrong payer" => branch["transaction"]["from"] = case["recipient"].clone(),
                "wrong token" => branch["code"][pool.token0.as_str()] = json!("0x6000"),
                "wrong router" => branch["code"][ROUTER] = json!("0x6000"),
                "wrong pool" => branch["code"][pool.pool_id.as_str()] = json!("0x6000"),
                "wrong amount" => {
                    branch["receipt"]["logs"][0]["data"] = json!(format!("0x{:064x}", 1))
                }
                "removed log" => branch["receipt"]["logs"][0]["removed"] = json!(true),
                "wrong swap emitter" => branch["receipt"]["logs"][2]["address"] = json!(ROUTER),
                "revert with logs" => branch["receipt"]["status"] = json!("0x0"),
                "wrong fee" => branch["receipt"]["effectiveGasPrice"] = json!("0x1"),
                "reorg" => observation.change_block = true,
                "receipt disappeared" => observation.change_receipt = true,
                _ => unreachable!(),
            }
            rpc.observe(Some(observation));
            let (http, body) = post(api, URI, &payload, true).await;
            assert_eq!(http, StatusCode::UNPROCESSABLE_ENTITY, "{fault}");
            assert_eq!(body["error"], "EVM_NODE_RECEIPT_MISMATCH", "{fault}");
            rejected += 1;
        }
        rpc.observe(None);
    }
    assert_eq!(export.len(), 16);
    assert_eq!(checked.len(), 8);
    assert_eq!(witnessed.len(), 8);
    let tracked = tracked::check(&dual, rpc, second, report, cases, &witnessed).await;
    let registered = registrations
        .recover(&dual, rpc, second, report, cases, &witnessed)
        .await;
    if let Some(dir) = std::env::var_os("XONE_PANCAKE_PREP_DIR") {
        let path = std::path::Path::new(&dir).join("pancake-tracked.json");
        serde_json::to_writer(std::fs::File::create_new(path).unwrap(), &tracked).unwrap();
        for (name, rows) in [
            ("pancake-receipts.json", &export),
            ("pancake-balances.json", &checked),
            ("pancake-witness.json", &witnessed),
            ("pancake-registered.json", &registered),
        ] {
            let file = std::fs::File::create_new(std::path::Path::new(&dir).join(name)).unwrap();
            serde_json::to_writer(file, rows).unwrap();
        }
    }
    eprintln!(
        "Pancake matched 16 two-node observations and {} finalized balance checks",
        witnessed.len()
    );
    eprintln!(
        "Pancake checked {} VM balance pairs with transaction boundary and mutation controls",
        checked.len()
    );
    eprintln!(
        "Pancake receipt API matched {} observations plus 12 derived controls and rejected {rejected} invalid responses",
        export.len()
    );
}
