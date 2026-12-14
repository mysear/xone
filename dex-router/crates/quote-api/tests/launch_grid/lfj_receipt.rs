//! Recommit Ganache fills under synthetic Avalanche headers. Only the model
//! needs synthetic ERC20 logs. Never send the raw signature to the API.
use super::{
    rpc::Archive,
    signed::{Case, TENANT},
    Api,
};
#[path = "lfj_receipt_accounts.rs"]
mod accounts;
#[path = "lfj_approval_receipt.rs"]
mod approval;
#[path = "lfj_receipt_pending.rs"]
mod pending;
#[path = "lfj_receipt_proofs.rs"]
mod proofs;
#[path = "../common/receipt_wire.rs"]
mod wire;
use alloy_primitives::keccak256;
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

const USDC: &str = "0xb97ef9ef8734c71904d8002f8b6bc66dd9c48a6e";
const USDT: &str = "0x9702230a8ea53601f5cd2dc00fdbc13d4df4a8c7";
const BTC: &str = "0x152b9d0fdc40c096757f570a51e494bd4b943e50";
const WAVAX: &str = "0xb31f66aa3c1e785363f0875a1b74e27b85fd66c7";

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    Found,
    Archived,
    Absent,
    Pending,
    PendingRace,
    MissingWire,
    Paired,
    Disagree,
    Observer,
    WrongGenesis,
    WrongBinding,
    WrongTransactionRoot,
    WrongReceiptRoot,
    WrongBloom,
    WrongCode,
    WrongFee,
    WrongTransfer,
    WrongPool,
    Reorg,
    WrongParent,
    WrongRefund,
    MissingWitness,
    WrongWire,
    Delayed,
    ChangedNeighbor,
    TargetOnly,
    Followed,
    BadNative,
    BadAllowance,
    WrongAllowanceLeaf,
    BadNonce,
    BadSell,
    BadBuy,
    BadReserve,
    BadRefund,
    BadExecutor,
    Shifted,
    Replacement,
    NewAnchor,
    ShortFinality,
    FarFinality,
    LongerFinality,
    ForkFinality,
    BrokenLink,
    AlteredProof,
    WrongPayerLeaf,
    WrongExecutorLeaf,
    EthereumLeaf,
    WrongTokenLeaf,
    UsdcHighBit,
    WrongProxyPointer,
    WrongImplementationCode,
    WrongTokenCode,
    AlteredStorageNode,
    AlteredStorageValue,
    DuplicateStorageSlot,
    MissingStorageSlot,
    WrongStorageKey,
}

fn number(v: &Value) -> u64 {
    u64::from_str_radix(v.as_str().unwrap().strip_prefix("0x").unwrap(), 16).unwrap()
}
fn hex_num(n: u64) -> Value {
    json!(format!("0x{n:x}"))
}

fn commit(block: &mut Value) {
    let mut fields = Vec::new();
    for key in [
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
        "extDataHash",
        "baseFeePerGas",
        "extDataGasUsed",
        "blockGasCost",
        "blobGasUsed",
        "excessBlobGas",
        "parentBeaconBlockRoot",
        "timestampMilliseconds",
        "minDelayExcess",
        "targetExponent",
        "minPriceExponent",
        "settledHeight",
        "settledGasUnix",
        "settledGasNumerator",
        "settledExcess",
    ] {
        if block[key].is_null() {
            break;
        }
        match key {
            "difficulty"
            | "number"
            | "gasLimit"
            | "gasUsed"
            | "timestamp"
            | "baseFeePerGas"
            | "extDataGasUsed"
            | "blockGasCost"
            | "blobGasUsed"
            | "excessBlobGas"
            | "timestampMilliseconds"
            | "minDelayExcess"
            | "targetExponent"
            | "minPriceExponent"
            | "settledHeight"
            | "settledGasUnix"
            | "settledGasNumerator"
            | "settledExcess" => number(&block[key]).encode(&mut fields),
            _ => bytes(&block[key]).as_slice().encode(&mut fields),
        }
    }
    block["hash"] = json!(format!("{:#x}", keccak256(list(fields))));
}

fn transfer(token: &str, from: &str, to: &str, value: &Value) -> Value {
    let topic = |a: &str| format!("0x{:0>64}", &a[2..]);
    let amount = value.as_str().unwrap().parse::<u128>().unwrap();
    json!({"address":token,"topics":[format!("{:#x}",keccak256(b"Transfer(address,address,uint256)")),topic(from),topic(to)],"data":format!("0x{amount:064x}")})
}

fn recipient(b: &Value) -> String {
    let abi = bytes(&b["transaction"]["data"]);
    let offset = if b.get("lfj_first").is_some() { 2 } else { 3 };
    format!(
        "0x{}",
        hex::encode(&abi[16 + 32 * offset..36 + 32 * offset])
    )
}

fn events(case: &Case, receipt: &Value, s: Scenario) -> Vec<Value> {
    let b = &case.latest["binding"];
    let owner = b["transaction"]["from"].as_str().unwrap();
    let executor = b["transaction"]["to"].as_str().unwrap();
    let recipient = &recipient(b);
    let sell = b["allowance"]["token"].as_str().unwrap();
    let pool_events = receipt["logs"].as_array().unwrap();
    let mut logs = Vec::new();
    let mut leg = |events: &[Value],
                   lfj: bool,
                   token_in: &str,
                   token_out: &str,
                   payer: &str,
                   to: &str,
                   paid: &Value,
                   sent: &Value| {
        let pool = events[0]["address"].as_str().unwrap();
        let credit = transfer(token_in, payer, pool, paid);
        let debit = transfer(token_out, pool, to, sent);
        if lfj {
            logs.push(credit);
            logs.extend_from_slice(events);
            logs.push(debit);
        } else {
            logs.push(debit);
            logs.push(credit);
            logs.extend_from_slice(events);
        }
    };
    if let Some(first) = b["lfj_first"].as_bool() {
        let (a, c) = pool_events.split_at(if first { pool_events.len() - 1 } else { 1 });
        leg(
            a,
            first,
            sell,
            USDC,
            owner,
            executor,
            &b["max_input"],
            &b["mid_delivered"],
        );
        leg(
            c,
            !first,
            USDC,
            if first { USDT } else { BTC },
            executor,
            recipient,
            &b["mid_input"],
            &b["expected_output"],
        );
        if b["intermediate_surplus"] != "0" && s != Scenario::WrongRefund {
            logs.push(transfer(USDC, executor, owner, &b["intermediate_surplus"]));
        }
    } else {
        leg(
            pool_events,
            true,
            sell,
            if sell == USDC { WAVAX } else { USDC },
            owner,
            recipient,
            &b["max_input"],
            &b["expected_output"],
        );
    }
    if s == Scenario::WrongTransfer {
        logs[0]["data"] = json!(format!("0x{:064x}", 1));
    }
    if s == Scenario::Paired {
        let mut approval = transfer(sell, owner, executor, &json!("0"));
        approval["topics"][0] = json!(format!(
            "{:#x}",
            keccak256(b"Approval(address,address,uint256)")
        ));
        logs.insert(usize::from(b.get("lfj_first").is_some()), approval);
    }
    if s == Scenario::WrongPool {
        let event = logs
            .iter_mut()
            .find(|log| log["address"] == pool_events[0]["address"])
            .unwrap();
        event["address"] = json!(executor);
    }
    logs
}

struct Observation {
    approval: Option<approval::Contracts>,
    evidence: Option<proofs::Evidence>,
    pending: Value,
    accounts: accounts::Balances,
    block: Value,
    child: Option<Value>,
    window: Option<Window>,
    receipt: Value,
    raw: String,
    previous: Option<(Value, String)>,
    code: Value,
}

struct Window {
    start: Value,
    receipt: Value,
    raw: String,
    waiting: Value,
}

// Two executions are first settled together at target + 2. The intermediate
// header is still pending and the query must also walk back to target - 1.
fn delayed(target: &mut Observation, mut prior: Observation, scenario: Scenario) {
    let height = number(&prior.block["number"]) + 1;
    let time = number(&target.block["timestamp"]);
    prior.block["timestamp"] = hex_num(time - 1);
    prior.block["timestampMilliseconds"] = hex_num((time - 1) * 1000);
    commit(&mut prior.block);
    target.block["parentHash"] = prior.block["hash"].clone();
    target.block["number"] = hex_num(height);
    commit(&mut target.block);
    for (r, b) in [
        (&mut prior.receipt, &prior.block),
        (&mut target.receipt, &target.block),
    ] {
        r["blockHash"] = b["hash"].clone();
        r["blockNumber"] = b["number"].clone();
        for log in r["logs"].as_array_mut().unwrap() {
            log["blockHash"] = b["hash"].clone();
            log["blockNumber"] = b["number"].clone();
        }
    }
    let anchor = target.child.as_mut().unwrap();
    let mut waiting = anchor.clone();
    waiting["parentHash"] = target.block["hash"].clone();
    waiting["number"] = hex_num(height + 1);
    waiting["settledHeight"] = hex_num(height - 2);
    waiting["receiptsRoot"] = json!(root(&[]));
    waiting["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
    commit(&mut waiting);
    anchor["number"] = hex_num(height + 2);
    anchor["timestamp"] = hex_num(time + 2);
    anchor["timestampMilliseconds"] = hex_num((time + 2) * 1000);
    anchor["parentHash"] = waiting["hash"].clone();
    anchor["settledHeight"] = hex_num(height);
    let combined = root(&[
        receipt_wire(&mut prior.receipt),
        receipt_wire(&mut target.receipt),
    ]);
    assert_ne!(anchor["receiptsRoot"], combined);
    if scenario != Scenario::TargetOnly {
        anchor["receiptsRoot"] = json!(combined);
    }
    let mut bloom = bytes(&target.receipt["logsBloom"]);
    for (entry, earlier) in bloom.iter_mut().zip(bytes(&prior.receipt["logsBloom"])) {
        *entry |= earlier;
    }
    anchor["logsBloom"] = json!(format!("0x{}", hex::encode(bloom)));
    commit(anchor);
    if scenario == Scenario::ChangedNeighbor {
        // The adjacent receipt remains internally consistent. Only its
        // inclusion in the combined root exposes this alteration.
        let gas = number(&prior.receipt["gasUsed"]) + 1;
        prior.receipt["gasUsed"] = hex_num(gas);
        prior.receipt["cumulativeGasUsed"] = hex_num(gas);
    }
    target.window = Some(Window {
        start: prior.block,
        receipt: prior.receipt,
        raw: prior.raw,
        waiting,
    });
}

fn mined(
    archive: &Archive,
    case: &Case,
    obs: &Value,
    s: Scenario,
    previous: Option<(&Case, &Value)>,
) -> Observation {
    use Scenario::*;
    let mut block = archive.header.clone();
    let original = block["hash"].clone();
    commit(&mut block);
    assert_eq!(block["hash"], original, "archived Coreth layout");
    let height = number(&block["number"]) + 1;
    let time = number(&obs["block"]["timestamp"]);
    let hel = block.get("settledHeight").is_some();
    let mut r = obs["receipt"].clone();
    let tx_hash = r["transactionHash"].clone();
    let gas = number(&r["gasUsed"]);
    let tip = case.latest["lfjFees"]["maxPriorityFeePerGas"]
        .as_str()
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let price = number(&block["baseFeePerGas"]) + tip;
    r["effectiveGasPrice"] = hex_num(if s == WrongFee { price + 1 } else { price });
    r["blockNumber"] = hex_num(height);
    if s != Archived && r["status"] == "0x1" {
        r["logs"] = json!(events(case, &r, s));
    }
    // Paired puts a revert first. Followed and the approval/swap pair put
    // the target first, so its event need not equal the final allowance.
    let followed = s == Followed || (s == Archived && previous.is_some());
    let mut receipts = Vec::new();
    let mut wires = Vec::new();
    let mut hashes = Vec::new();
    let mut prior = previous.map(|(prior_case, prior_obs)| {
        let mut prior = prior_obs["receipt"].clone();
        prior["blockNumber"] = hex_num(height);
        prior["effectiveGasPrice"] = hex_num(price);
        hashes.push(prior["transactionHash"].clone());
        wires.push(bytes(&json!(prior_case.signed_transaction)));
        receipts.push(receipt_wire(&mut prior));
        r["transactionIndex"] = hex_num(1);
        r["cumulativeGasUsed"] = hex_num(gas + number(&prior["gasUsed"]));
        (prior, prior_case.signed_transaction.clone())
    });
    receipts.push(receipt_wire(&mut r));
    let mut receipt_root = json!(root(&receipts));
    let bad = json!(format!("0x{}", "ed".repeat(32)));
    if s == WrongReceiptRoot {
        receipt_root = bad.clone();
    }
    let mut raw = case.signed_transaction.clone();
    wires.push(bytes(&json!(raw)));
    if s == WrongWire {
        raw = "0x02".into();
    }
    hashes.push(tx_hash.clone());
    if followed {
        let (other, _) = prior.as_mut().unwrap();
        other["transactionIndex"] = hex_num(1);
        r["transactionIndex"] = hex_num(0);
        block["gasUsed"] = r["cumulativeGasUsed"].clone();
        other["cumulativeGasUsed"] = block["gasUsed"].clone();
        r["cumulativeGasUsed"] = hex_num(gas);
        receipt_root = json!(root(&[receipt_wire(&mut r), receipt_wire(other)]));
        wires.reverse();
        hashes.reverse();
    }
    block["transactionsRoot"] = if s == WrongTransactionRoot {
        bad.clone()
    } else {
        json!(root(&wires))
    };
    block["transactions"] = json!(hashes);
    block["parentHash"] = original;
    block["number"] = hex_num(height);
    block["timestamp"] = hex_num(time);
    if !followed {
        block["gasUsed"] = r["cumulativeGasUsed"].clone();
    }
    if s == Replacement {
        block["stateRoot"] = json!(format!("0x{}", "aa".repeat(32)));
    }
    let mut bloom = bytes(&r["logsBloom"]);
    if let Some((other, _)) = &prior {
        for (entry, other) in bloom.iter_mut().zip(bytes(&other["logsBloom"])) {
            *entry |= other;
        }
    }
    let bloom = json!(format!("0x{}", hex::encode(bloom)));
    if hel {
        // SAE header gas is not the sum of this execution block's receipts.
        block["gasUsed"] = archive.header["gasUsed"].clone();
        assert_ne!(block["gasUsed"], r["cumulativeGasUsed"]);
        block["timestampMilliseconds"] = hex_num(time * 1000);
        block["settledHeight"] = hex_num(height - 1);
        block["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
        block["receiptsRoot"] = json!(root(&[]));
    } else {
        block["logsBloom"] = bloom.clone();
        block["receiptsRoot"] = receipt_root.clone();
    }
    if s == WrongBloom && !hel {
        block["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
    }
    commit(&mut block);
    r["blockHash"] = block["hash"].clone();
    if let Some((prev, _)) = &mut prior {
        prev["blockHash"] = block["hash"].clone();
        if followed {
            let first = r["logs"].as_array().unwrap().len();
            let hash = prev["transactionHash"].clone();
            for (i, log) in prev["logs"].as_array_mut().unwrap().iter_mut().enumerate() {
                log["removed"] = json!(false);
                log["blockHash"] = block["hash"].clone();
                log["blockNumber"] = hex_num(height);
                log["transactionHash"] = hash.clone();
                log["transactionIndex"] = hex_num(1);
                log["logIndex"] = hex_num((first + i) as u64);
            }
        }
    }
    let index = r["transactionIndex"].clone();
    for (i, log) in r["logs"].as_array_mut().unwrap().iter_mut().enumerate() {
        log["removed"] = json!(false);
        log["blockNumber"] = hex_num(height);
        log["blockHash"] = block["hash"].clone();
        log["transactionHash"] = tx_hash.clone();
        log["transactionIndex"] = index.clone();
        log["logIndex"] = hex_num(i as u64);
    }
    let child = hel.then(|| {
        let mut next = block.clone();
        next["parentHash"] = if s == WrongParent {
            bad
        } else {
            block["hash"].clone()
        };
        next["number"] = hex_num(height + 1);
        next["timestamp"] = hex_num(time + 1);
        next["timestampMilliseconds"] = hex_num((time + 1) * 1000);
        next["settledHeight"] = hex_num(height);
        next["transactions"] = json!([]);
        next["transactionsRoot"] = json!(root(&[]));
        next["gasUsed"] = json!("0x0");
        next["logsBloom"] = bloom;
        if s == WrongBloom {
            next["logsBloom"] = json!(format!("0x{}", "00".repeat(256)));
        }
        next["receiptsRoot"] = receipt_root;
        if s == NewAnchor {
            next["stateRoot"] = json!(format!("0x{}", "55".repeat(32)));
        }
        commit(&mut next);
        next
    });
    let code = if s == WrongCode {
        json!("0x01")
    } else {
        archive.code[r["to"].as_str().unwrap()].clone()
    };
    assert!(code.is_string());
    Observation {
        approval: None,
        evidence: None,
        pending: Value::Null,
        accounts: accounts::Balances::new(case, obs, &r),
        block,
        child,
        window: None,
        receipt: r,
        raw,
        previous: prior,
        code,
    }
}

struct Node {
    url: String,
    reads: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}
impl Drop for Node {
    fn drop(&mut self) {
        self.task.abort();
    }
}

fn respond(obs: &Observation, s: Scenario, count: &AtomicUsize, req: Value) -> Json<Value> {
    use Scenario::*;
    let block = &obs.block;
    let params = &req["params"];
    let hash = &obs.receipt["transactionHash"];
    let result = match req["method"].as_str().unwrap() {
        "eth_getBlockByNumber"
            if params[0] == "0x0" && obs.approval.is_some() && s != WrongGenesis =>
        {
            json!({"number":"0x0","hash":super::rpc::GENESIS})
        }
        method @ ("eth_getCode" | "eth_getStorageAt" | "eth_call") if obs.approval.is_some() => obs
            .approval
            .as_ref()
            .unwrap()
            .respond(obs, s, method, params),
        "eth_chainId" => json!("0xa86a"),
        "eth_getBlockByNumber" if params[0] == "0x0" => {
            let byte = if s == WrongGenesis { "cd" } else { "ab" };
            json!({"number":"0x0","hash":format!("0x{}",byte.repeat(32))})
        }
        "eth_getTransactionReceipt" => {
            assert_eq!(params, &json!([hash]));
            if matches!(s, Absent | Pending | MissingWire)
                || (s == PendingRace && count.fetch_add(1, Ordering::Relaxed) == 0)
            {
                Value::Null
            } else {
                obs.receipt.clone()
            }
        }
        "eth_getTransactionByHash" => {
            assert_eq!(params, &json!([hash]));
            if s == Absent {
                Value::Null
            } else {
                obs.pending.clone()
            }
        }
        "eth_getProof" => obs.evidence.as_ref().unwrap().account(obs, s, params),
        "eth_getBlockByNumber" if params[0] == "finalized" => {
            assert_eq!(params[1], false);
            obs.evidence.as_ref().unwrap().tip(s)
        }
        "eth_getBlockByNumber" => {
            assert_eq!(params[1], false);
            let mut header = std::iter::once(block)
                .chain(obs.child.iter())
                .chain(obs.window.iter().flat_map(|w| [&w.start, &w.waiting]))
                .find(|b| b["number"] == params[0])
                .cloned()
                .unwrap_or_else(|| obs.evidence.as_ref().unwrap().header(s, &params[0]));
            let reads = count.fetch_add(1, Ordering::Relaxed);
            if s == Reorg && reads >= 1 + usize::from(obs.child.is_some()) {
                header["stateRoot"] = json!(format!("0x{}", "dc".repeat(32)));
                commit(&mut header);
            }
            header
        }
        "eth_getBlockReceipts" if params[0] != block["hash"] => {
            let w = obs.window.as_ref().unwrap();
            assert_eq!(params[0], w.start["hash"]);
            json!([w.receipt])
        }
        "eth_getBlockReceipts" => {
            assert_eq!(params, &json!([block["hash"]]));
            match &obs.previous {
                Some((r, _)) if r["transactionIndex"] == "0x1" => json!([obs.receipt, r]),
                Some((r, _)) => json!([r, obs.receipt]),
                None => json!([obs.receipt]),
            }
        }
        "eth_getRawTransactionByHash" if params[0] != *hash => {
            let (r, wire) = match &obs.window {
                Some(w) => (&w.receipt, &w.raw),
                None => {
                    let (r, wire) = obs.previous.as_ref().unwrap();
                    (r, wire)
                }
            };
            assert_eq!(params[0], r["transactionHash"]);
            json!(wire)
        }
        "eth_getRawTransactionByHash" => {
            assert_eq!(params, &json!([hash]));
            if s == MissingWire {
                Value::Null
            } else {
                json!(obs.raw)
            }
        }
        "eth_getCode" => {
            assert_eq!(
                params,
                &json!([obs.receipt["to"],{"blockHash":block["hash"],"requireCanonical":true}])
            );
            obs.code.clone()
        }
        method => obs.accounts.respond(obs, s, method, params),
    };
    Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
}

async fn serve(obs: Arc<Observation>, s: Scenario) -> Node {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let reads = Arc::new(AtomicUsize::new(0));
    let count = reads.clone();
    let stub = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| {
            let obs = obs.clone();
            let count = count.clone();
            async move { respond(&obs, s, &count, req) }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    Node { url, reads, task }
}

async fn request(fresh: &Api, body: &Value, token: &str, wire: &str) -> (u16, Value) {
    post_receipt(fresh, body, token, wire, "/v1/transactions/lfj/receipt").await
}

async fn post_receipt(
    fresh: &Api,
    body: &Value,
    token: &str,
    wire: &str,
    path: &str,
) -> (u16, Value) {
    let response = fresh
        .handler()
        .oneshot(
            Request::post(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status().as_u16();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    assert!(!value
        .to_string()
        .to_ascii_lowercase()
        .contains(&wire[wire.len() - 48..]));
    (status, value)
}

async fn verify(
    api: &Api,
    archive: &Archive,
    case: &Case,
    row: &Value,
    s: Scenario,
    previous: Option<(&Case, &Value)>,
) {
    use Scenario::*;
    let mut obs = mined(archive, case, row, s, previous.filter(|_| s == Paired));
    if matches!(s, Delayed | ChangedNeighbor | TargetOnly) {
        let (other, sample) = previous.unwrap();
        delayed(&mut obs, mined(archive, other, sample, Found, None), s);
    }
    let obs = Arc::new(obs);
    let node = serve(obs.clone(), s).await;
    let witness = match s {
        Paired => Some(serve(obs.clone(), Found).await),
        Disagree => Some(serve(obs.clone(), Absent).await),
        _ => None,
    };
    let mut fresh = Api::new((*api.config).clone()).unwrap();
    let cfg = &mut Arc::make_mut(&mut fresh.config).config;
    cfg.chains[0].rpc_urls = vec![node.url.clone()];
    cfg.chains[0].genesis_hash = format!("0x{}", "ab".repeat(32));
    if let Some(w) = &witness {
        cfg.api.lfj_receipt_witness_rpc = w.url.clone();
    }
    let mut body = json!({
        "transactionHash":obs.receipt["transactionHash"],
        "binding":case.latest["binding"],
        "checkBalances":s==Found,
        "checkWitness":witness.is_some()||s==MissingWitness
    });
    if s == WrongBinding {
        body["binding"]["max_input"] = json!("1");
    }
    let token = if s == Observer {
        TENANT
    } else {
        fresh.config.token.as_str()
    };
    let (status, value) = request(&fresh, &body, token, &case.signed_transaction).await;
    let (expected, error) = match s {
        Observer => (403, "TENANT_POLICY_DENIED"),
        WrongGenesis => (422, "EVM_RPC_WRONG_GENESIS"),
        WrongBinding => (422, "LFJ_RECEIPT_BINDING_MISMATCH"),
        MissingWitness => (503, "LFJ_RECEIPT_WITNESS_CONFIG"),
        Disagree => (422, "EVM_NODE_RECEIPT_WITNESS_MISMATCH"),
        Reorg => (409, "SNAPSHOT_REORGED"),
        Found | Absent | Paired | Delayed => (200, ""),
        _ => (422, "EVM_NODE_RECEIPT_MISMATCH"),
    };
    assert_eq!(status, expected, "{s:?}: {}", value["error"]);
    if status != 200 {
        assert_eq!(value["error"], error, "{s:?}");
        assert!(value["settlement"].is_null());
        return;
    }
    for key in [
        "finalized",
        "submitted",
        "broadcast",
        "verified",
        "quoteVerified",
    ] {
        assert_eq!(value[key], false, "{s:?} {key}");
    }
    assert_eq!(value["transactionHash"], obs.receipt["transactionHash"]);
    if s == Found {
        obs.accounts.verify(&value);
    } else {
        assert_eq!(value["balancesVerified"], false);
    }
    if s == Absent {
        assert_eq!(value["status"], "NOT_OBSERVED");
        assert!(value["settlement"].is_null());
        return;
    }
    let required = if obs.window.is_some() {
        6
    } else if obs.child.is_some() {
        4
    } else {
        2
    };
    assert_eq!(node.reads.load(Ordering::Relaxed), required);
    if let Some(w) = witness {
        assert_eq!(w.reads.load(Ordering::Relaxed), required);
        assert_eq!(value["witness"]["matched"], true);
        assert_eq!(value["witness"]["sources"], 2);
    }
    verify_settlement(&obs, case, &value, s);
}

fn verify_settlement(obs: &Observation, case: &Case, value: &Value, s: Scenario) {
    let success = obs.receipt["status"] == "0x1";
    let binding = &case.latest["binding"];
    let result = &value["settlement"];
    assert_eq!(
        value["status"],
        if success { "SUCCESS" } else { "REVERTED" }
    );
    assert_eq!(result["status"], value["status"]);
    assert_eq!(value["bindingHash"], binding["binding_hash"]);
    assert_eq!(value["blockHash"], obs.block["hash"]);
    assert_eq!(value["transactionIndex"], obs.receipt["transactionIndex"]);
    let anchor = obs.child.as_ref().unwrap_or(&obs.block);
    let start = obs.window.as_ref().map_or(&obs.block, |w| &w.start);
    assert_eq!(
        value["receiptCommitment"],
        json!({
            "kind":if obs.child.is_some(){"coreth-sae"}else{"coreth"},
            "anchorNumber":anchor["number"],"anchorHash":anchor["hash"],
            "receiptsRoot":anchor["receiptsRoot"],
            "windowStart":start["number"],"windowEnd":obs.block["number"]
        })
    );
    let price = number(&obs.receipt["effectiveGasPrice"]);
    let gas = number(&obs.receipt["gasUsed"]);
    assert_eq!(result["gasUsed"], gas.to_string());
    assert_eq!(result["effectiveGasPrice"], price.to_string());
    assert_eq!(
        result["nativeFee"],
        (u128::from(gas) * u128::from(price)).to_string()
    );
    assert_eq!(result["nonce"], "9");
    for (name, key) in [
        ("spent", "max_input"),
        ("received", "expected_output"),
        ("intermediateDelivered", "mid_delivered"),
        ("intermediateSpent", "mid_input"),
        ("intermediateSurplus", "intermediate_surplus"),
    ] {
        assert_eq!(
            result[name],
            if success {
                binding[key].as_str().unwrap_or("0")
            } else {
                "0"
            },
            "{s:?} {name}"
        );
    }
}

pub(super) async fn check(
    api: &Api,
    archive: &Archive,
    cases: &[Case],
    rows: &[Value],
    signed_journal: &std::path::Path,
) {
    use Scenario::*;
    approval::check(api, archive, cases, rows).await;
    for (case, row) in cases.iter().zip(rows) {
        proofs::check_archived(api, archive, case, &row["archived"]).await;
        verify(api, archive, case, &row["success"], Found, None).await;
        verify(api, archive, case, &row["revert"], Found, None).await;
    }
    println!("LFJ archived ERC20 HTTP: {} success/revert pairs, allowance and state proofs checked, altered transfers rejected", cases.len());
    let mut scenarios = vec![
        Absent,
        Paired,
        Disagree,
        Observer,
        WrongGenesis,
        WrongBinding,
        WrongTransactionRoot,
        WrongReceiptRoot,
        WrongBloom,
        WrongCode,
        WrongFee,
        WrongTransfer,
        WrongPool,
        Reorg,
        MissingWitness,
        WrongWire,
    ];
    if archive.header.get("settledHeight").is_some() {
        scenarios.push(WrongParent);
        for s in [Delayed, ChangedNeighbor, TargetOnly] {
            verify(
                api,
                archive,
                &cases[0],
                &rows[0]["success"],
                s,
                Some((&cases[1], &rows[1]["success"])),
            )
            .await;
        }
        println!("LFJ SAE: two nonempty execution blocks, delayed anchor, altered neighbor and target-only root rejected");
    } else {
        assert_eq!(cases[0].latest["binding"]["intermediate_surplus"], "239");
        scenarios.push(WrongRefund);
    }
    for s in scenarios.iter().copied() {
        let prefix = (s == Paired).then_some((&cases[1], &rows[1]["revert"]));
        verify(api, archive, &cases[0], &rows[0]["success"], s, prefix).await;
    }
    accounts::check(api, archive, cases, rows).await;
    pending::check(api, archive, cases, rows, signed_journal).await;
    proofs::check(api, archive, cases, rows).await;
    println!(
        "LFJ receipt HTTP: {} successes and reverts, absence, paired witness and {} rejections",
        cases.len(),
        scenarios.len() - 2
    );
}
