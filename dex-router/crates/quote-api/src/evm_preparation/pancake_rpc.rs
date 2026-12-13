//! Controlled JSON-RPC for the single, no-LM Pancake V3 preparation fixture.
//! The router and factory are the lowercase eth_getCode results retrieved from
//! https://bsc-dataseed.bnbchain.org at "latest" on 2026-12-13 for ROUTER and
//! PANCAKE_V3_BSC_FACTORY. Production code checks their pinned SHA-256 digests.
//! The block, balances and call returns are controlled. The optional signed
//! replay supplies the same pool and token runtimes that it executes.
use super::pancake_observation::Observation;
use axum::{extract::State, routing::post, Json, Router};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use xone_domain::{v3::PANCAKE_V3_BSC_FACTORY as FACTORY, Pool, SnapshotRef};
use xone_execution_plan::pancake_v3::{DEPLOYER, GENESIS, ROUTER, WBNB};

const ROUTER_CODE: &str = include_str!("../../../../test/fixtures/evm/pancake-v3/router.hex");
const FACTORY_CODE: &str = include_str!("../../../../test/fixtures/evm/pancake-v3/factory.hex");

#[derive(Clone, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Codes {
    pool_code: String,
    token0_code: String,
    token1_code: String,
}

impl Codes {
    pub fn synthetic() -> Self {
        Self {
            pool_code: "0x60005000".into(),
            token0_code: "0x60015000".into(),
            token1_code: "0x60025000".into(),
        }
    }

    pub fn bind(&self, pool: &mut Pool) -> BTreeMap<String, String> {
        let digest = |code: &str| {
            let bytes = hex::decode(code.strip_prefix("0x").unwrap()).unwrap();
            assert!((1..=24576).contains(&bytes.len()));
            hex::encode(Sha256::digest(bytes))
        };
        pool.v3.as_mut().unwrap().code_sha256 = digest(&self.pool_code);
        BTreeMap::from([
            (pool.token0.clone(), digest(&self.token0_code)),
            (pool.token1.clone(), digest(&self.token1_code)),
        ])
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Mode {
    Ready,
    WrongPoolCode,
    Allowance,
    Mismatch,
    NonceChanged,
    Lm,
    ControlError,
}

struct Bank {
    observation: Option<Observation>,
    proofs: Value,
    proof_reads: usize,
    after_proofs: Option<Value>,
    child: Option<(Value, Value)>,
    child_reads: usize,
    hints: Option<Value>,
    hint_reads: usize,
    pool: Pool,
    codes: Codes,
    anchor: Value,
    header: Value,
    calls: BTreeMap<(String, String), String>,
    mode: Mode,
    caller: String,
    sell: String,
    swap: Value,
    returned: u64,
    limit: u64,
    pending_reads: usize,
    swaps: usize,
}

pub struct Rpc {
    pub url: String,
    bank: Arc<Mutex<Bank>>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Rpc {
    pub fn source(&self, root: &Value, proofs: &Value, reorg: bool) {
        let mut bank = self.bank.lock().unwrap();
        bank.header["stateRoot"] = root.clone();
        bank.proofs = proofs.clone();
        bank.proof_reads = 0;
        bank.after_proofs = reorg.then(|| {
            let mut moved = bank.header.clone();
            moved["hash"] = json!(format!("0x{:064x}", 919));
            moved
        });
    }

    pub fn headers(&self, first: &Value, after: Option<Value>) {
        let mut bank = self.bank.lock().unwrap();
        bank.header = first.clone();
        bank.after_proofs = after;
        bank.proof_reads = 0;
    }

    pub fn proof_reads(&self) -> usize {
        self.bank.lock().unwrap().proof_reads
    }

    pub fn child_headers(&self, first: &Value, second: &Value) {
        let mut bank = self.bank.lock().unwrap();
        bank.child = Some((first.clone(), second.clone()));
        bank.child_reads = 0;
        bank.proof_reads = 0;
    }

    pub fn child_reads(&self) -> usize {
        self.bank.lock().unwrap().child_reads
    }

    pub fn discovery(&self, hints: &Value) {
        let mut bank = self.bank.lock().unwrap();
        bank.hints = Some(hints.clone());
        bank.hint_reads = 0;
    }

    pub fn hint_reads(&self) -> usize {
        self.bank.lock().unwrap().hint_reads
    }

    pub fn observe(&self, observation: Option<Observation>) {
        self.bank.lock().unwrap().observation = observation;
    }

    pub fn expect(&self, quote: &Value, binding: &Value, mode: Mode) {
        let mut bank = self.bank.lock().unwrap();
        let tx = &binding["transaction"];
        assert_eq!(tx["to"], ROUTER);
        bank.mode = mode;
        bank.caller = tx["from"].as_str().unwrap().into();
        bank.sell = binding["context"]["sell_token"].as_str().unwrap().into();
        bank.swap =
            json!({"from":bank.caller,"to":ROUTER,"data":tx["data"],"gas":"0x7a120","value":"0x0"});
        let (limit, returned) = if quote["kind"] == "EXACT_OUT" {
            ("maxSellAmount", "consumedIn")
        } else {
            ("sellAmount", "grossBuyAmount")
        };
        bank.limit = quote[limit].as_str().unwrap().parse().unwrap();
        bank.returned = quote[returned].as_str().unwrap().parse().unwrap();
        bank.pending_reads = 0;
    }

    pub fn swap_calls(&self) -> usize {
        self.bank.lock().unwrap().swaps
    }
}

fn word(addr: &str) -> String {
    format!("{:0>64}", &addr[2..])
}

fn selector(sig: &str) -> String {
    format!("0x{}", hex::encode(&alloy_primitives::keccak256(sig)[..4]))
}

// Only the getters of this controlled pool are supported. Matching complete
// arguments catches a swapped address or a lookup at the wrong fee tier.
fn getters(pool: &Pool) -> BTreeMap<(String, String), String> {
    let v3 = pool.v3.as_ref().unwrap();
    let oracle = v3.oracle.as_ref().unwrap();
    assert_eq!(v3.tick, 0);
    assert_eq!(oracle.observation_index, 0);
    let id = pool.pool_id.as_str();
    let mut calls = BTreeMap::new();
    let mut add = |target: &str, data: String, result: String| {
        calls.insert((target.into(), data), format!("0x{result}"));
    };
    for (to, sig, address) in [
        (ROUTER, "factory()", FACTORY),
        (ROUTER, "deployer()", DEPLOYER),
        (ROUTER, "WETH9()", WBNB),
        (id, "factory()", FACTORY),
        (id, "token0()", pool.token0.as_str()),
        (id, "token1()", pool.token1.as_str()),
    ] {
        add(to, selector(sig), word(address));
    }
    for (a, b) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
        add(
            FACTORY,
            format!(
                "{}{}{}{:064x}",
                selector("getPool(address,address,uint24)"),
                word(a),
                word(b),
                pool.fee_numerator
            ),
            word(id),
        );
    }
    for sig in [
        "lmPool()",
        "feeGrowthGlobal0X128()",
        "feeGrowthGlobal1X128()",
    ] {
        add(id, selector(sig), "0".repeat(64));
    }
    add(id, selector("protocolFees()"), "0".repeat(128));
    add(
        id,
        selector("fee()"),
        format!("{:064x}", pool.fee_numerator),
    );
    add(
        id,
        selector("liquidity()"),
        hex::encode(v3.liquidity.to_be_bytes().unwrap()),
    );
    add(
        id,
        selector("slot0()"),
        format!(
            "{}{:064x}{:064x}{:064x}{:064x}{:064x}{:064x}",
            hex::encode(v3.sqrt_price_x96.to_be_bytes().unwrap()),
            0,
            0,
            1,
            1,
            v3.fee_protocol,
            1
        ),
    );
    add(
        id,
        format!("{}{:064x}", selector("observations(uint256)"), 0),
        format!(
            "{:064x}{:064x}{:064x}{:064x}",
            oracle.latest_observation.block_timestamp, 0, 0, 1
        ),
    );
    calls
}

impl Bank {
    fn read(&mut self, method: &str, params: &Value) -> Value {
        let target = &params[0];
        match method {
            "eth_chainId" => json!("0x38"),
            "eth_getBlockByNumber" if target == "0x0" => json!({"number":"0x0","hash":GENESIS}),
            "eth_getBlockByNumber" if target == &self.header["number"] => {
                if self.proof_reads > 0 {
                    if let Some(header) = &self.after_proofs {
                        return header.clone();
                    }
                }
                self.header.clone()
            }
            "eth_getBlockByNumber" if self.child.is_some() => {
                let h =
                    u64::from_str_radix(&self.header["number"].as_str().unwrap()[2..], 16).unwrap();
                assert_eq!(params, &json!([format!("0x{:x}", h + 1), false]));
                let (first, second) = self.child.as_ref().unwrap();
                self.child_reads += 1;
                if self.child_reads == 1 {
                    first.clone()
                } else {
                    second.clone()
                }
            }
            "eth_createAccessList" => {
                let hint = &self.hints.as_ref().unwrap()[self.hint_reads];
                let mut expected = self.swap.clone();
                if self.hint_reads != 0 {
                    expected["to"] = hint["to"].clone();
                    expected["data"] = hint["data"].clone();
                }
                assert_eq!(params, &json!([expected, self.header["number"]]));
                self.hint_reads += 1;
                json!({"accessList":hint["accessList"],"gasUsed":"0x123"})
            }
            "eth_getProof" => {
                assert_eq!(params[2], self.header["number"]);
                let proof = &self.proofs[target.as_str().unwrap()];
                assert_eq!(proof["address"], *target);
                self.proof_reads += 1;
                if self.hints.is_some() {
                    let mut result = proof.clone();
                    let keys = params[1].as_array().unwrap();
                    assert!(keys.windows(2).all(|k| k[0].as_str() < k[1].as_str()));
                    let rows = proof["storageProof"].as_array().unwrap();
                    result["storageProof"] = Value::Array(
                        keys.iter()
                            .map(|key| rows.iter().find(|row| &row["key"] == key).unwrap().clone())
                            .collect(),
                    );
                    return result;
                }
                proof.clone()
            }
            "eth_getTransactionCount" if target == &self.caller && params[1] == "pending" => {
                self.pending_reads += 1;
                if self.mode == Mode::NonceChanged && self.pending_reads > 1 {
                    json!("0x2")
                } else {
                    json!("0x1")
                }
            }
            "eth_getStorageAt" if params == &json!([self.pool.pool_id, "0x10008", self.anchor]) => {
                json!(format!("0x{:064x}", u8::from(self.mode == Mode::Lm)))
            }
            _ => {
                assert_eq!(params[1], self.anchor);
                match method {
                    "eth_getCode" if target == ROUTER => json!(ROUTER_CODE.trim()),
                    "eth_getCode" if target == FACTORY => json!(FACTORY_CODE.trim()),
                    "eth_getCode"
                        if target == &self.pool.pool_id && self.mode == Mode::WrongPoolCode =>
                    {
                        json!("0x60005000")
                    }
                    "eth_getCode" if target == &self.pool.pool_id => json!(self.codes.pool_code),
                    "eth_getCode" if target == &self.pool.token0 => json!(self.codes.token0_code),
                    "eth_getCode" if target == &self.pool.token1 => json!(self.codes.token1_code),
                    "eth_getCode" if target == &self.caller => json!("0x"),
                    "eth_getBalance" if target == &self.caller => json!("0xde0b6b3a7640000"),
                    "eth_getTransactionCount" if target == &self.caller => json!("0x1"),
                    "eth_call" if target == &self.swap => {
                        self.swaps += 1;
                        json!(format!(
                            "0x{:064x}",
                            self.returned + u64::from(self.mode == Mode::Mismatch)
                        ))
                    }
                    "eth_call" => self.contract(target),
                    _ => panic!("unexpected {method} for controlled pool"),
                }
            }
        }
    }

    fn contract(&self, call: &Value) -> Value {
        assert_eq!(call["from"], self.caller);
        let addr = call["to"].as_str().unwrap();
        let data = call["data"].as_str().unwrap();
        if addr == self.sell {
            if data == format!("0x70a08231{}", word(&self.caller)) {
                return json!(format!("0x{:064x}", self.limit));
            }
            assert_eq!(
                data,
                format!("0xdd62ed3e{}{}", word(&self.caller), word(ROUTER))
            );
            return json!(format!(
                "0x{:064x}",
                self.limit - u64::from(self.mode == Mode::Allowance)
            ));
        }
        json!(self.calls[&(addr.into(), data.into())])
    }
}

async fn handler(State(state): State<Arc<Mutex<Bank>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut bank = state.lock().unwrap();
    let params = &req["params"];
    if let Some(observation) = &mut bank.observation {
        let result = observation.read(req["method"].as_str().unwrap(), params);
        return Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}));
    }
    let selector = params.as_array().unwrap().last();
    if selector.is_some_and(|s| {
        s["requireCanonical"] == true && s["blockHash"] != bank.anchor["blockHash"]
    }) {
        let message = if bank.mode == Mode::ControlError {
            "contract reverted"
        } else {
            "unknown block"
        };
        return Json(
            json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32000,"message":message}}),
        );
    }
    let result = bank.read(req["method"].as_str().unwrap(), params);
    Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
}

pub async fn serve(pool: &Pool, snapshot: &SnapshotRef, codes: Codes, base_fee: u64) -> Rpc {
    let b = &snapshot.block;
    let bank = Arc::new(Mutex::new(Bank {
        observation: None,
        proofs: Value::Null,
        proof_reads: 0,
        after_proofs: None,
        child: None,
        child_reads: 0,
        hints: None,
        hint_reads: 0,
        pool: pool.clone(),
        codes,
        anchor: json!({"blockHash":b.hash,"requireCanonical":true}),
        header: json!({"number":format!("0x{:x}",b.number_or_slot),"hash":b.hash,"parentHash":b.parent_hash,
            "timestamp":format!("0x{:x}",b.timestamp_ms/1000),"stateRoot":format!("0x{}","77".repeat(32)),"baseFeePerGas":format!("0x{base_fee:x}")}),
        calls: getters(pool),
        mode: Mode::Ready,
        caller: String::new(),
        sell: String::new(),
        swap: Value::Null,
        returned: 0,
        limit: 0,
        pending_reads: 0,
        swaps: 0,
    }));
    let app = Router::new()
        .route("/", post(handler))
        .with_state(bank.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Rpc { url, bank, task }
}
