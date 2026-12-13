//! Synthetic mined OP block using the signed transaction from the quote fixture.
use super::{address, base_deposit, sign_base_fixture, Api, BASE_TENANT};
#[path = "../common/receipt_wire.rs"]
mod wire;
use alloy_primitives::{keccak256, U256};
use alloy_rlp::Encodable;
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
use wire::{bytes, list, receipt_wire, root};
use xone_execution_preparation::op_packed_cost::{
    data_cost, decode_packed_attributes, DataFeeRule,
};

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
enum Case {
    Success,
    Reverted,
    Absent,
    Pending,
    PendingRace,
    MissingWire,
    ChangedWire,
    PendingField(&'static str),
    PendingGas(u64),
    WrongSignature,
    WrongTxRoot,
    WrongReceiptRoot,
    WrongFee,
    WrongTransfer,
    MissingSwap,
    DuplicateSwap,
    EarlySwap,
    WrongSwapAmount,
    WrongSwapSender,
    WrongSwapRecipient,
    WrongSwapPool,
    LowGas,
    Reorg,
    Observer,
    WrongBinding,
    WrongCode,
    WrongDepositNonce,
    WrongHeaderDa,
    WrongReceiptDa,
    WrongDaScalar,
    MissingRecord,
    NoJournal,
    Ambiguous,
    WrongNative,
    WrongSell,
    WrongBuy,
    WrongNonce,
    Interior,
    WrongGenesis,
    PayerIsMiner,
    MissingMinerCredit,
    WrongVault,
    WrongMiner,
    DifferentBalance,
    WrongPoolBalance,
    WrongExecutor,
    DifferentExecutor,
    WrongAllowance,
}

#[derive(Clone, Copy, PartialEq)]
enum Journal {
    Off,
    Start,
    Resume,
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
    wire
}

pub(super) fn expected_transfers(q: &Value) -> Vec<Value> {
    transfers(q, Case::Success)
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
        // Mutate the specified side. For splits conserve the two-leg sum.
        let index = usize::from(q["kind"] == "EXACT_IN");
        for i in (index..logs.len()).step_by(2) {
            let n = u128::from_str_radix(&logs[i]["data"].as_str().unwrap()[2..], 16).unwrap();
            logs[i]["data"] = json!(format!("0x{:064x}", if i == index { n + 1 } else { n - 1 }));
        }
    }
    logs
}

// Synthesize complete events for the standalone fault tests. Mutations
// precede receipt trie and header construction so inclusion still verifies.
fn swap_logs(q: &Value, executor: &Value, case: Case) -> Vec<Value> {
    let mut logs = Vec::new();
    let topic = |a: &Value| format!("0x{:0>64}", &a.as_str().unwrap()[2..]);
    let swap = format!(
        "{:#x}",
        keccak256(b"Swap(address,address,int256,int256,uint160,uint128,int24)")
    );
    let ctx = &q["executionBinding"];
    let zero = ctx["sellToken"] == "0x4200000000000000000000000000000000000006";
    for pair in transfers(q, case).chunks_exact(2) {
        let pool = format!("0x{}", &pair[0]["topics"][1].as_str().unwrap()[26..]);
        let output = U256::from_be_slice(&bytes(&pair[0]["data"])).wrapping_neg();
        let input = U256::from_be_slice(&bytes(&pair[1]["data"]));
        let (a, b) = if zero {
            (input, output)
        } else {
            (output, input)
        };
        let price = 1u128 << 96;
        let liquidity = 1_000_000_000_000_000_000u64;
        let data = format!("0x{a:064x}{b:064x}{price:064x}{liquidity:064x}{:064x}", 0);
        logs.extend_from_slice(pair);
        logs.push(
            json!({"address":pool,"topics":[swap,topic(executor),topic(&ctx["recipient"])],
            "data":data,"removed":false}),
        );
    }
    match case {
        Case::MissingSwap => {
            logs.pop();
        }
        Case::DuplicateSwap => logs.push(logs.last().unwrap().clone()),
        Case::EarlySwap => logs.swap(1, 2),
        Case::WrongSwapAmount => {
            let mut data = bytes(&logs[2]["data"]);
            data[31] ^= 1;
            logs[2]["data"] = json!(format!("0x{}", hex::encode(data)));
        }
        Case::WrongSwapSender => logs[2]["topics"][1] = json!(topic(&ctx["caller"])),
        Case::WrongSwapRecipient => logs[2]["topics"][2] = json!(topic(executor)),
        Case::WrongSwapPool => {
            logs[2]["address"] = if logs.len() == 3 {
                json!("0xd0b53d9277642d899df5c87a3966a349a798f224")
            } else {
                logs[5]["address"].clone()
            }
        }
        _ => {}
    }
    for (i, log) in logs.iter_mut().enumerate() {
        log["logIndex"] = json!(format!("0x{i:x}"));
    }
    logs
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

fn mined(
    q: &Value,
    build: &Value,
    wire: &[u8],
    case: Case,
    tail: Option<&[u8]>,
    vm_receipt: Option<&Value>,
) -> (Value, Value, Vec<u8>, u64) {
    let snapshot = &q["snapshotRef"]["block"];
    let height = format!("0x{:x}", snapshot["number_or_slot"].as_u64().unwrap() + 1);
    let tx_hash = format!("{:#x}", keccak256(wire));
    let deposit = base_deposit(&Value::Null, &height);
    let raw = deposit_wire(&deposit);
    assert_eq!(deposit["hash"], format!("{:#x}", keccak256(&raw)));
    let input = bytes(&deposit["input"]);
    let params = decode_packed_attributes(&input).unwrap();
    let cost = data_cost(&params, DataFeeRule::Fjord, wire, wire.len()).unwrap();
    let l1: u64 = cost.l1_data_fee_native.to_string().parse().unwrap();
    // Jovian skips deposits and truncates each user transaction's size before scaling.
    let scalar = u16::from_be_bytes(input[176..178].try_into().unwrap());
    let da = cost.estimated_da_bytes_scaled.unwrap() / 1_000_000 * u64::from(scalar);
    assert!(da > 0);
    let reported = l1 + u64::from(case == Case::WrongFee);
    let status = if case == Case::Reverted { "0x0" } else { "0x1" };
    let (gas, logs) = match vm_receipt {
        Some(receipt) => {
            assert!(tail.is_none());
            assert_eq!(receipt["transactionHash"], tx_hash);
            assert_eq!(receipt["status"], status);
            assert_eq!(receipt["effectiveGasPrice"], "0x7");
            let gas = u64::from_str_radix(&receipt["gasUsed"].as_str().unwrap()[2..], 16).unwrap();
            (gas, receipt["logs"].clone())
        }
        None => (
            if case == Case::LowGas {
                21_000
            } else {
                300_000
            },
            Value::Array(swap_logs(q, &build["transaction"]["to"], case)),
        ),
    };
    let mut receipts = json!([
        {"transactionHash":deposit["hash"],"transactionIndex":"0x0","type":"0x7e","status":"0x1",
         "depositNonce":"0x7","depositReceiptVersion":"0x1","gasUsed":"0xc350","cumulativeGasUsed":"0xc350",
         "from":deposit["from"],"to":deposit["to"],"contractAddress":null,"effectiveGasPrice":"0x0","logs":[]},
        {"transactionHash":tx_hash,"transactionIndex":"0x1","type":"0x2",
         "status":status,
         "gasUsed":format!("0x{gas:x}"),"cumulativeGasUsed":format!("0x{:x}",gas+50_000),"effectiveGasPrice":"0x7",
         "l1Fee":format!("0x{reported:x}"),"operatorFeeScalar":"0x1","operatorFeeConstant":"0x11",
         "l1GasUsed":format!("0x{:x}",cost.l1_gas_used),"l1GasPrice":"0x3e8","l1BlobBaseFee":"0x1",
         "l1BaseFeeScalar":"0xf4240","l1BlobBaseFeeScalar":"0x1",
         "daFootprintGasScalar":format!("0x{scalar:x}"),"blobGasUsed":format!("0x{da:x}"),
         "from":build["transaction"]["from"],"to":build["transaction"]["to"],"contractAddress":null,
         "logs":logs}
    ]);
    let mut total_da = da;
    let mut wires = vec![raw.clone(), wire.to_vec()];
    if let Some(next) = tail {
        // A second swap from this payer reverts after the target. Its fees and
        // nonce change must not be included in the target transaction's delta.
        let mut other = receipts[1].clone();
        let next_cost = data_cost(&params, DataFeeRule::Fjord, next, next.len()).unwrap();
        let next_da = next_cost.estimated_da_bytes_scaled.unwrap() / 1_000_000 * u64::from(scalar);
        total_da += next_da;
        other["transactionHash"] = json!(format!("{:#x}", keccak256(next)));
        other["transactionIndex"] = json!("0x2");
        other["status"] = json!("0x0");
        other["logs"] = json!([]);
        other["cumulativeGasUsed"] = json!(format!("0x{:x}", 650_000));
        other["l1Fee"] = json!(format!("0x{:x}", next_cost.l1_data_fee_native.0));
        other["l1GasUsed"] = json!(format!("0x{:x}", next_cost.l1_gas_used));
        other["blobGasUsed"] = json!(format!("0x{next_da:x}"));
        receipts.as_array_mut().unwrap().push(other);
        wires.push(next.to_vec());
    }
    let receipt_root = root(
        &receipts
            .as_array_mut()
            .unwrap()
            .iter_mut()
            .map(receipt_wire)
            .collect::<Vec<_>>(),
    );
    let hashes: Vec<_> = receipts
        .as_array()
        .unwrap()
        .iter()
        .map(|r| &r["transactionHash"])
        .collect();
    let zero = format!("0x{}", "00".repeat(32));
    let mut block = json!({
        "number":height,"parentHash":snapshot["hash"],"timestamp":format!("0x{:x}",snapshot["timestamp_ms"].as_u64().unwrap()/1000+2),
        "transactions":hashes,"transactionsRoot":root(&wires),
        "receiptsRoot":receipt_root,"stateRoot":format!("0x{}","ab".repeat(32)),
        "logsBloom":receipts[1]["logsBloom"],"gasLimit":"0x1c9c380","gasUsed":receipts[wires.len()-1]["cumulativeGasUsed"],"baseFeePerGas":"0x3",
        "miner":address(4),"difficulty":"0x0","mixHash":zero,"nonce":"0x0000000000000000",
        "sha3Uncles":format!("{:#x}",keccak256([0xc0u8])),"uncles":[],"withdrawals":[],"withdrawalsRoot":zero,
        "extraData":"0x0100000032000000060000000000000001","blobGasUsed":format!("0x{total_da:x}"),"excessBlobGas":"0x0",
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
    if matches!(case, Case::PayerIsMiner | Case::MissingMinerCredit) {
        block["miner"] = build["transaction"]["from"].clone();
    }
    // Use the same synthetic predecessor even before upgrading a journal
    // entry from single-node to paired observation.
    block["parentHash"] = Head::Behind.tag(&block)["hash"].clone();
    commit_header(&mut block);
    for receipt in receipts.as_array_mut().unwrap() {
        receipt["blockHash"] = block["hash"].clone();
        receipt["blockNumber"] = json!(height);
        let index = receipt["transactionIndex"].clone();
        let hash = receipt["transactionHash"].clone();
        for log in receipt["logs"].as_array_mut().unwrap() {
            // Only inclusion metadata changes in the synthetic OP envelope.
            assert!(log.get("removed").is_none_or(|v| v == false));
            log["removed"] = json!(false);
            log["transactionHash"] = hash.clone();
            log["transactionIndex"] = index.clone();
            log["blockHash"] = block["hash"].clone();
            log["blockNumber"] = json!(height);
        }
    }
    (block, receipts, raw, l1)
}

// Project a Jovian block with controlled funding and vaults. Shanghai pays
// only the execution fee, so its native balances cannot stand in for these.
fn balances(q: &Value, l1: u64, gas: u64, case: Case) -> Value {
    let delta = |name: &str| -> u128 {
        if case == Case::Reverted {
            0
        } else {
            q[name].as_str().unwrap().parse().unwrap()
        }
    };
    let native = 1_000_000_000u64;
    // The transaction tips the beneficiary (7 - 3) wei per gas.
    let credit = if case == Case::PayerIsMiner {
        4 * gas
    } else {
        0
    };
    let sell = 3_000_000_000_000_000_000u128;
    // Both before and after differ. The local delta still agrees, so only
    // comparing the complete observations can reject the discrepancy.
    let buy = 41u128 + u128::from(case == Case::DifferentBalance);
    let operator = 100 * gas + 17;
    let gross = l1 + 7 * gas + operator;
    let native_after = native + credit - gross - u64::from(case == Case::WrongNative);
    let account =
        |before: u64, after: u64| json!({"before":before.to_string(),"after":after.to_string()});
    let mut accounts = json!({
        "0x4200000000000000000000000000000000000019":account(11,11+3*gas),
        "0x420000000000000000000000000000000000001a":account(12,12+l1+u64::from(case==Case::WrongVault)),
        "0x420000000000000000000000000000000000001b":account(13,13+operator)
    });
    accounts[q["executionBinding"]["caller"].as_str().unwrap()] = account(native, native_after);
    if !matches!(case, Case::PayerIsMiner | Case::MissingMinerCredit) {
        accounts[address(4)] = account(14, 14 + 4 * gas + u64::from(case == Case::WrongMiner));
    }
    json!({
        "nativeAccounts":accounts,
        "payerCost":{"gross_charge":gross.to_string(),
            "fee_credits_returned_to_payer":credit.to_string(),
            "net_native_debit":(native-native_after).to_string()},
        "payerNativeBefore":native.to_string(),
        "payerNativeAfter":native_after.to_string(),
        "callerSellBefore":sell.to_string(),
        "callerSellAfter":(sell-delta("consumedIn")-u128::from(case==Case::WrongSell)).to_string(),
        "recipientBuyBefore":buy.to_string(),
        "recipientBuyAfter":(buy+delta("grossBuyAmount")+u128::from(case==Case::WrongBuy)).to_string(),
        "nonceBefore":9,"nonceAfter":if case==Case::WrongNonce {9} else {10}
    })
}

fn balance_rpc(
    method: &str,
    params: &Value,
    block: &Value,
    ctx: &Value,
    target: &Value,
    amounts: &Value,
) -> Value {
    assert_eq!(
        params[1],
        json!({"blockHash":block["hash"],"requireCanonical":true})
    );
    let traced = method == "debug_traceCall";
    let interior = block["transactions"].as_array().unwrap().len() == 3;
    let before = traced && params[2]["txIndex"] == "0x1";
    if !before {
        assert_eq!(traced, interior);
        if traced {
            assert_eq!(params[2]["txIndex"], "0x2");
        }
    }
    let caller = ctx["caller"].as_str().unwrap();
    let native_balance = |owner: &str| {
        let recorded = &amounts["nativeAccounts"][owner][if before { "before" } else { "after" }];
        format!("0x{:x}", recorded.as_str().unwrap().parse::<u64>().unwrap())
    };
    if traced && params[2]["tracer"] == "prestateTracer" {
        let owner = params[0]["to"].as_str().unwrap();
        let nonce = if owner == caller {
            amounts[if before { "nonceBefore" } else { "nonceAfter" }].clone()
        } else {
            json!(1)
        };
        return json!({(owner):{"balance":native_balance(owner),"nonce":nonce}});
    }
    if method == "eth_getBalance" {
        return json!(native_balance(params[0].as_str().unwrap()));
    }
    if method == "eth_getTransactionCount" {
        assert_eq!(params[0], caller);
        return json!(format!("0x{:x}", amounts["nonceAfter"].as_u64().unwrap()));
    }
    let output = pool_audit::token_call(&params[0], ctx, target, amounts, before);
    if traced {
        assert_eq!(params[2]["tracer"], "callTracer");
        json!({"output":output})
    } else {
        json!(output)
    }
}

#[path = "base_pending.rs"]
mod pending;
#[path = "base_pool_audit.rs"]
mod pool_audit;
#[path = "base_state_proof.rs"]
mod state_proof;
#[path = "base_token_proof.rs"]
pub(super) mod token_proof;
#[path = "base_witness.rs"]
mod witness;
use witness::Head;

struct Node {
    url: String,
    expected_block: Value,
    expected_balances: Value,
    expected_proof: Value,
    expected_tokens: Value,
    l1: u64,
    server: tokio::task::JoinHandle<()>,
    calls: Arc<std::sync::Mutex<Vec<String>>>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.server.abort();
    }
}

struct Mock<'a> {
    q: &'a Value,
    runtime: &'a Value,
    build: &'a Value,
    wire: &'a [u8],
    genesis: &'a str,
    vm_row: Option<&'a Value>,
}

impl Mock<'_> {
    async fn start(
        &self,
        case: Case,
        head: Head,
        allow_balances: bool,
        tail: Option<Vec<u8>>,
    ) -> Node {
        self.start_with_proof(case, head, allow_balances, tail, None)
            .await
    }

    async fn start_with_proof(
        &self,
        case: Case,
        head: Head,
        allow_balances: bool,
        tail: Option<Vec<u8>>,
        proof: Option<state_proof::Mode>,
    ) -> Node {
        use axum::response::IntoResponse;
        use Case::*;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let genesis = self.genesis.to_owned();
        let runtime = self.runtime.clone();
        let target = self.build["transaction"]["to"].clone();
        let raw_tx = format!("0x{}", hex::encode(self.wire));
        let ctx = self.q["executionBinding"].clone();
        let (mut block, mut receipts, raw, l1) = mined(
            self.q,
            self.build,
            self.wire,
            case,
            tail.as_deref(),
            self.vm_row.map(|row| &row["receipt"]),
        );
        let gas = u64::from_str_radix(&receipts[1]["gasUsed"].as_str().unwrap()[2..], 16).unwrap();
        let mut amounts = balances(self.q, l1, gas, case);
        if let Some(row) = self.vm_row {
            pool_audit::measured(&mut amounts, row);
        } else {
            amounts["poolAudit"] = pool_audit::synthetic(self.q, case);
        }
        let (accounts, expected_proof, expected_tokens) = match proof {
            Some(mode) => state_proof::attach(self, &mut block, &mut receipts, &amounts, mode),
            None => (Value::Null, Value::Null, Value::Null),
        };
        let expected_block = block["hash"].clone();
        let pending_tx = pending::transaction(self, case);
        let expected_balances = amounts.clone();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = calls.clone();

        let code = if case == WrongCode {
            json!("0x00")
        } else {
            runtime
        };

        let raw_deposit = format!("0x{}", hex::encode(raw));
        let reads = Arc::new(AtomicUsize::new(0));
        let tag_reads = Arc::new(AtomicUsize::new(0));

        let stub = Router::new().route(
            "/",
            post(move |Json(request): Json<Value>| async move {
                let params = &request["params"];
                seen.lock()
                    .unwrap()
                    .push(request["method"].as_str().unwrap().to_string());
                if head == Head::Down {
                    return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
                }
                let result = match request["method"].as_str().unwrap() {
                    "eth_chainId" => json!("0x2105"),
                    "eth_getBlockByNumber" if params[0] == "0x0" => {
                        json!({"number":"0x0","hash":genesis})
                    }
                    "eth_getTransactionReceipt" => {
                        assert_eq!(params, &json!([block["transactions"][1]]));
                        match case {
                            PendingRace if reads.fetch_add(1, Ordering::Relaxed) > 0 => {
                                receipts[1].clone()
                            }
                            Absent | Pending | PendingRace | MissingWire | ChangedWire
                            | PendingField(_) | PendingGas(_) => Value::Null,
                            _ => receipts[1].clone(),
                        }
                    }
                    "eth_getTransactionByHash" => {
                        assert_eq!(params, &json!([block["transactions"][1]]));
                        pending_tx
                    }
                    "eth_getBlockByNumber" if params[0] == "finalized" => {
                        assert_eq!(params, &json!(["finalized", false]));
                        head.observed_tag(&block, tag_reads.fetch_add(1, Ordering::Relaxed))
                    }
                    "eth_getBlockByNumber" if params[0] != block["number"] => {
                        head.canonical(&block, params)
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
                    "eth_getRawTransactionByHash"
                        if case == Interior && params[0] == block["transactions"][2] =>
                    {
                        json!(format!("0x{}", hex::encode(tail.unwrap())))
                    }
                    "eth_getRawTransactionByHash" => {
                        assert_eq!(params, &json!([block["transactions"][1]]));
                        match case {
                            MissingWire => Value::Null,
                            ChangedWire => json!(format!("{raw_tx}00")),
                            _ => json!(raw_tx),
                        }
                    }
                    "eth_getProof" => {
                        let proof = &accounts[params[0].as_str().unwrap()];
                        assert!(proof.is_object());
                        let slots: Vec<_> = proof["storageProof"].as_array().unwrap().iter().map(|p| &p["key"]).collect();
                        assert_eq!(params, &json!([params[0], slots, {"blockHash":block["hash"],"requireCanonical":true}]));
                        proof.clone()
                    }
                    "eth_getCode" => {
                        assert_eq!(
                            params,
                            &json!([target,{"blockHash":block["hash"],"requireCanonical":true}])
                        );
                        code
                    }
                    method @ ("eth_getBalance"
                    | "eth_call"
                    | "eth_getTransactionCount"
                    | "debug_traceCall") => {
                        assert!(allow_balances);
                        balance_rpc(method, params, &block, &ctx, &target, &amounts)
                    }
                    other => panic!("unexpected RPC {other}"),
                };
                // Each RPC uses a fresh client. Close from the mock side so
                // parallel runs need fewer client ports held in TIME_WAIT.
                (
                    [(axum::http::header::CONNECTION, "close")],
                    Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result})),
                )
                    .into_response()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
        Node {
            url,
            server,
            calls,
            expected_block,
            expected_balances,
            expected_proof,
            expected_tokens,
            l1,
        }
    }
}

async fn post_receipt(fresh: &Api, body: &Value, case: Case) -> (u16, Value) {
    use Case::*;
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

    let status = response.status().as_u16();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    (status, value)
}

// The two executions are alternatives for one signed envelope. Start each
// from the same signed registration. Gas and event payloads come from the VM,
// while the OP deposit, receipt positions and block commitment are synthetic.
async fn verify_execution(
    api: &Api,
    mock: &Mock<'_>,
    signed_journal: &std::path::Path,
    rows: &Value,
) {
    let dir = tempfile::tempdir().unwrap();
    for (label, case, expected) in [
        ("success", Case::Success, "SUCCESS"),
        ("revert", Case::Reverted, "REVERTED"),
    ] {
        let row = &rows[label];
        let node = Mock {
            vm_row: Some(row),
            ..*mock
        }
        .start_with_proof(
            case,
            Head::Off,
            true,
            None,
            Some(state_proof::Mode::Tokens(token_proof::Mode::Valid)),
        )
        .await;
        let path = dir.path().join(label);
        std::fs::copy(signed_journal, &path).unwrap();
        let mut config = (*api.config).clone();
        config.config.api.transaction_receipt_journal = path.to_str().unwrap().into();
        let mut fresh = Api::new(config).unwrap();
        let chain = &mut Arc::make_mut(&mut fresh.config).config.chains[0];
        chain.rpc_urls = vec![node.url.clone()];
        chain.genesis_hash = mock.genesis.into();
        let body = json!({"persist":true,"checkTokenProof":true,"bindingHash":mock.build["bindingHash"],
            "transactionHash":row["receipt"]["transactionHash"]});
        let (status, result) = post_receipt(&fresh, &body, case).await;
        assert_eq!(status, 200, "{label} {}", result["error"]);
        assert_eq!(result["blockHash"], node.expected_block);
        assert_eq!(result["journal"]["checkPoolBalances"], true);
        assert_eq!(result["journal"]["checkStateProof"], true);
        assert_eq!(result["stateProof"], node.expected_proof);
        assert_eq!(result["journal"]["checkTokenProof"], true);
        assert_eq!(result["tokenProof"], node.expected_tokens);
        assert_eq!(result["journal"]["checkBalances"], true);
        for (name, amount) in node.expected_balances.as_object().unwrap() {
            assert_eq!(
                result["settlement"]["balances"][name], *amount,
                "{label} {name}"
            );
        }
        assert!(!result.to_string().contains(&hex::encode(mock.wire)));
        assert!(!std::fs::read_to_string(path)
            .unwrap()
            .contains(&hex::encode(mock.wire)));
        crate::signed_binding::recovered(&result, mock.build, expected);
        super::base_signed_vm::check_http(row, &result);
    }
}

pub(super) async fn verify(
    api: &Api,
    q: &Value,
    runtime: &Value,
    build: &Value,
    key: &secp256k1::SecretKey,
    signed_journal: &std::path::Path,
    execution: Option<&Value>,
) {
    use Case::*;
    let original = sign_base_fixture(key, build, 9, 600_000);
    let directory = tempfile::tempdir().unwrap();
    let journal = directory.path().join("base.ndjson");
    let one_shot = [
        Success,
        Reverted,
        Absent,
        WrongSignature,
        WrongTxRoot,
        WrongReceiptRoot,
        WrongFee,
        WrongTransfer,
        MissingSwap,
        DuplicateSwap,
        EarlySwap,
        WrongSwapAmount,
        WrongSwapSender,
        WrongSwapRecipient,
        WrongSwapPool,
        LowGas,
        Reorg,
        Observer,
        WrongBinding,
        WrongCode,
        WrongDepositNonce,
        WrongHeaderDa,
        WrongReceiptDa,
        WrongDaScalar,
    ]
    .into_iter()
    .map(|case| (case, Journal::Off, 0, 0));
    let rejected = one_shot.len() - 3;
    use Journal::{Resume, Start};
    // Every step reopens the same file with an empty API. Equal observations
    // are idempotent, failures must not append, and old success must not mask a reorg.
    let recovery = [
        (NoJournal, Start, 0, 0),
        (MissingRecord, Resume, 0, 0),
        (Ambiguous, Start, 0, 0),
        (Success, Start, 1, 0),
        (Success, Resume, 1, 0),
        (WrongNative, Resume, 1, 0),
        (WrongMiner, Resume, 1, 0),
        (WrongVault, Resume, 1, 0),
        (WrongSell, Resume, 1, 0),
        (WrongBuy, Resume, 1, 0),
        (WrongPoolBalance, Resume, 1, 0),
        (WrongExecutor, Resume, 1, 0),
        (WrongAllowance, Resume, 1, 0),
        (WrongNonce, Resume, 1, 0),
        (WrongGenesis, Resume, 1, 0),
        (Reorg, Resume, 1, 0),
        (Absent, Resume, 2, 1),
        (Success, Resume, 3, 1),
        (Reverted, Resume, 4, 2),
        (Interior, Resume, 5, 3),
        (MissingMinerCredit, Resume, 5, 3),
        (PayerIsMiner, Resume, 6, 4),
    ];
    for (case, mode, revision, reorganizations) in one_shot.chain(recovery) {
        let mut wire = original.clone();
        if case == WrongSignature {
            *wire.last_mut().unwrap() ^= 1;
        }
        let tail = (case == Interior).then(|| sign_base_fixture(key, build, 10, 600_000));
        let sensitive = format!("0x{}", hex::encode(&wire));
        let mut body =
            json!({"transactionHash":format!("{:#x}",keccak256(&wire)),"binding":build["binding"]});
        if case == WrongBinding {
            body["binding"]["binding_hash"] = json!("ab".repeat(32));
        }

        // No baseline installed and no cached quote or prepared transaction.
        let mut config = (*api.config).clone();
        if mode != Journal::Off {
            if case != NoJournal {
                config.config.api.transaction_receipt_journal =
                    journal.to_str().unwrap().to_owned();
            }
            body["persist"] = json!(true);
            if mode == Resume || case == Ambiguous {
                body["bindingHash"] = build["bindingHash"].clone();
            }
            if mode == Resume {
                body.as_object_mut().unwrap().remove("binding");
            }
            // Omitted on retry to ensure persisted checks cannot be weakened.
            if mode == Start {
                body["checkPoolBalances"] = json!(true);
            } else if case == Interior {
                body["checkPoolBalances"] = json!(false);
            }
        }
        let mut fresh = Api::new(config).unwrap();
        let chain = &mut Arc::make_mut(&mut fresh.config).config.chains[0];
        let genesis = format!(
            "0x{}",
            if case == WrongGenesis { "cd" } else { "ab" }.repeat(32)
        );
        let node = Mock {
            q,
            runtime,
            build,
            wire: &wire,
            genesis: &genesis,
            vm_row: None,
        }
        .start(case, Head::Off, mode != Journal::Off, tail)
        .await;
        chain.rpc_urls = vec![node.url.clone()];
        chain.genesis_hash = genesis;
        let (status, value) = post_receipt(&fresh, &body, case).await;
        let expected_block = &node.expected_block;
        let expected_balances = &node.expected_balances;
        let l1 = node.l1;
        assert!(value.get("witness").is_none());
        assert!(!value.to_string().contains(&sensitive[2..]));
        let (expected, error) = match case {
            MissingRecord => (404, "RECEIPT_NOT_FOUND"),
            WrongGenesis => (422, "EVM_RPC_WRONG_GENESIS"),
            NoJournal => (422, "RECEIPT_JOURNAL_UNAVAILABLE"),
            Ambiguous => (400, "INVALID_RECEIPT_REQUEST"),
            Observer => (403, "TENANT_POLICY_DENIED"),
            WrongBinding => (422, "BASE_V3_SPLIT_BINDING_MISMATCH"),
            Reorg => (409, "SNAPSHOT_REORGED"),
            Success | Reverted | Absent | Interior | PayerIsMiner => (200, ""),
            _ => (422, "EVM_NODE_RECEIPT_MISMATCH"),
        };
        assert_eq!(status, expected, "{case:?}: {}", value["error"]);
        if mode != Journal::Off && case != NoJournal {
            let saved = std::fs::read_to_string(&journal).unwrap();
            assert!(!saved.contains(&sensitive[2..]));
            assert_eq!(saved.lines().count(), revision, "{case:?}");
        }
        if expected != 200 {
            assert_eq!(
                value["error"],
                error,
                "{case:?}, received RPC methods: {:?}",
                node.calls.lock().unwrap()
            );
            assert!(value["settlement"].is_null());
            continue;
        }
        assert_eq!(value["transactionHash"], body["transactionHash"]);
        assert_eq!(value["bindingHash"], build["bindingHash"]);
        assert_eq!(value["authority"], "NODE_OBSERVATION");
        assert_eq!(value["bindingSource"], "CALLER_SUPPLIED");
        assert!(value.get("registrationReview").is_none());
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
        if mode != Journal::Off {
            let metadata = &value["journal"];
            assert_eq!(metadata["revision"], revision);
            assert_eq!(metadata["reorganizations"], reorganizations);
            assert_eq!(metadata["recovered"], mode == Resume);
            assert_eq!(metadata["checkBalances"], true);
            assert_eq!(metadata["checkPoolBalances"], true);
            if case != Absent {
                for (name, amount) in expected_balances.as_object().unwrap() {
                    assert_eq!(settlement["balances"][name], *amount, "{case:?} {name}");
                }
            }
        } else {
            assert!(settlement["balances"].is_null());
        }
        if case == Absent {
            assert_eq!(value["status"], "NOT_OBSERVED");
            assert!(settlement.is_null() && value["blockHash"].is_null());
            continue;
        }
        assert_eq!(&value["blockHash"], expected_block);
        assert_eq!(settlement["gasUsed"], 300000);
        assert_eq!(settlement["feeModel"], "JOVIAN");
        let fees = &settlement["fees"];
        assert_eq!(fees["l1_data_fee"], l1.to_string());
        assert_eq!(fees["operator_fee"], "30000017");
        assert_eq!(fees["gross_charge"], (l1 + 32_100_017).to_string());
        if matches!(case, Success | Interior | PayerIsMiner) {
            assert_eq!(value["status"], "SUCCESS");
            assert_eq!(settlement["spent"], q["consumedIn"]);
            assert_eq!(settlement["received"], q["grossBuyAmount"]);
            let limit = build["binding"]["max_input"]
                .as_str()
                .unwrap()
                .parse::<u128>()
                .unwrap();
            let spent = q["consumedIn"].as_str().unwrap().parse::<u128>().unwrap();
            assert_eq!(settlement["unspentLimit"], (limit - spent).to_string());
            assert_eq!(
                settlement["legs"].as_array().unwrap().len(),
                q["routes"].as_array().unwrap().len()
            );
        } else {
            assert_eq!(value["status"], "REVERTED");
            assert_eq!(settlement["spent"], "0");
            assert_eq!(settlement["received"], "0");
            assert_eq!(settlement["unspentLimit"], build["binding"]["max_input"]);
            assert_eq!(settlement["legs"], json!([]));
        }
    }
    let genesis = format!("0x{}", "ab".repeat(32));
    let mock = Mock {
        q,
        runtime,
        build,
        wire: &original,
        genesis: &genesis,
        vm_row: None,
    };
    if let Some(rows) = execution {
        verify_execution(api, &mock, signed_journal, rows).await;
    }
    witness::strict(api, &mock, signed_journal).await;
    state_proof::verify(api, &mock, signed_journal, key).await;
    token_proof::verify(api, &mock, signed_journal).await;
    pending::handoff(api, &mock, signed_journal).await;
    pending::verify(api, &mock, key).await;
    witness::verify(api, mock).await;
    println!(
        "synthetic Base {}: empty-cache success, revert, absent and {rejected} rejected receipt cases; {} journal and balance cases",
        q["kind"],recovery.len()
    );
}
