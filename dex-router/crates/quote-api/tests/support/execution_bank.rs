#![allow(dead_code)] // Different test targets exercise different protocol subsets.
use axum::{extract::State, routing::post, Json, Router};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
};
use xone_domain::{hash, scope_hash, BlockRef, Pool, Snapshot, SnapshotRef, SCHEMA_VERSION};
pub const AUTH: &str = "xone-execution-browser-test-only-2026";

fn block_position(pool: &Pool) -> (u64, u64) {
    if let Some(m) = &pool.meteora {
        (m.slot, m.timestamp)
    } else if let Some(r) = &pool.orca_whirlpool {
        (r.bank_slot, r.bank_unix_timestamp)
    } else if let Some(r) = &pool.raydium_clmm {
        (r.bank_slot, r.bank_unix_timestamp)
    } else if let Some(r) = &pool.raydium_cpmm {
        (r.bank_slot, r.bank_unix_timestamp)
    } else {
        let r = pool.pump.as_ref().unwrap();
        (r.slot, r.timestamp)
    }
}

fn sbf_python() -> tokio::process::Command {
    let executable = std::env::var_os("XONE_SBF_PYTHON").unwrap_or_else(|| "python3.11".into());
    tokio::process::Command::new(executable)
}

pub async fn serve_quote_head(
    reference: SnapshotRef,
    age: Arc<AtomicU64>,
) -> (String, tokio::task::JoinHandle<()>) {
    let owner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = owner.local_addr().unwrap();
    let path = format!("/internal/chains/{}/quote-head", reference.block.chain_key);
    let handler = Router::new().route(
        &path,
        axum::routing::get(move || {
            let mut head = reference.block.clone();
            let slots = age.load(Ordering::Acquire);
            if slots > 0 {
                head.number_or_slot += slots;
                head.parent_hash = reference.block.hash.clone();
                head.hash = bs58::encode([88u8; 32]).into_string();
            }
            let reference = reference.clone();
            async move {
                Json(json!({
                    "snapshotRef": reference,
                    "observedHead": head,
                    "observedAtMs": xone_observability::now_ms(),
                }))
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(owner, handler).await.unwrap() });
    (format!("http://{addr}"), task)
}

#[derive(Clone)]
pub struct Bank {
    pub data: Arc<Value>,
    pub mode: Arc<Mutex<String>>,
    pub calls: Arc<Mutex<Vec<String>>>,
    pub requests: Arc<Mutex<Vec<Value>>>,
    pub transactions: Arc<Mutex<BTreeMap<String, Value>>>,
}
impl Bank {
    pub fn new() -> Self {
        Self {
            data: Arc::new(
                serde_json::from_slice(
                    &std::fs::read(concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/../../test/contracts/meteora-execution-bank.json"
                    ))
                    .unwrap(),
                )
                .unwrap(),
            ),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn wsol(balance: Option<u64>) -> Self {
        let mut data: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/meteora-wsol-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        if let Some(balance) = balance {
            let original = data["originalSourceTokenAccount"]
                .as_str()
                .unwrap()
                .to_string();
            let key = data["sourceTokenAccount"].as_str().unwrap().to_string();
            let mut account = data["accounts"][&original].clone();
            let mut raw = STANDARD
                .decode(account["data"][0].as_str().unwrap())
                .unwrap();
            let rent = u64::from_le_bytes(raw[113..121].try_into().unwrap());
            raw[64..72].copy_from_slice(&balance.to_le_bytes());
            account["data"][0] = STANDARD.encode(raw).into();
            account["lamports"] = json!(rent + balance);
            data["accounts"][key] = account;
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn token2022(index: usize) -> Self {
        let fixture: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/meteora-token2022-execution-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        Self {
            data: Arc::new(fixture["cases"][index].clone()),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn raydium(index: usize) -> Self {
        let f: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/raydium-execution-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        Self {
            data: Arc::new(f["cases"][index].clone()),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn raydium_funding(index: usize) -> Self {
        let f: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/raydium-funding-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        Self {
            data: Arc::new(f["cases"][index].clone()),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn orca_adaptive(index: usize) -> Self {
        static FIXTURE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        let f = FIXTURE.get_or_init(|| {
            serde_json::from_slice(
                &std::fs::read(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../test/contracts/orca-adaptive-execution-bank.json"
                ))
                .unwrap(),
            )
            .unwrap()
        });
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            if data["accounts"].get(key).is_none() {
                data["accounts"][key] = value.clone();
            }
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn rayclmm_advanced(index: usize) -> Self {
        static FIXTURE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        let f = FIXTURE.get_or_init(|| {
            serde_json::from_slice(
                &std::fs::read(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../test/contracts/rayclmm-advanced-execution-bank.json"
                ))
                .unwrap(),
            )
            .unwrap()
        });
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            if data["accounts"].get(key).is_none() {
                data["accounts"][key] = value.clone();
            }
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn rayclmm(index: usize) -> Self {
        static FIXTURE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        let f = FIXTURE.get_or_init(|| {
            serde_json::from_slice(
                &std::fs::read(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../test/contracts/rayclmm-execution-bank.json"
                ))
                .unwrap(),
            )
            .unwrap()
        });
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            if data["accounts"].get(key).is_none() {
                data["accounts"][key] = value.clone();
            }
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn orca(index: usize) -> Self {
        static FIXTURE: std::sync::OnceLock<Value> = std::sync::OnceLock::new();
        let f = FIXTURE.get_or_init(|| {
            serde_json::from_slice(
                &std::fs::read(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../test/contracts/orca-execution-bank.json"
                ))
                .unwrap(),
            )
            .unwrap()
        });
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            if data["accounts"].get(key).is_none() {
                data["accounts"][key] = value.clone();
            }
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn pump_amm(index: usize) -> Self {
        let f: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/pump-amm-execution-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            data["accounts"][key] = value.clone();
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub fn pump_curve(index: usize) -> Self {
        let f: Value = serde_json::from_slice(
            &std::fs::read(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../test/contracts/pump-curve-execution-bank.json"
            ))
            .unwrap(),
        )
        .unwrap();
        let mut data = f["cases"][index].clone();
        for (key, value) in f["shared_accounts"].as_object().unwrap() {
            data["accounts"][key] = value.clone();
        }
        Self {
            data: Arc::new(data),
            mode: Arc::new(Mutex::new("ready".into())),
            calls: Default::default(),
            requests: Default::default(),
            transactions: Default::default(),
        }
    }
    pub async fn serve(&self) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handler = Router::new().route("/", post(rpc)).with_state(self.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, handler).await.unwrap();
        });
        (format!("http://{addr}"), task)
    }
    pub fn api(&self, rpc: &str) -> (xone_quote_api::Api, Snapshot) {
        self.api_with_manifest(rpc, None)
    }
    pub fn api_with_manifest(
        &self,
        rpc: &str,
        manifest: Option<&str>,
    ) -> (xone_quote_api::Api, Snapshot) {
        self.api_with_browser_amm(rpc, manifest, None)
    }
    pub fn api_with_browser_amm(
        &self,
        rpc: &str,
        manifest: Option<&str>,
        extra_pool: Option<Pool>,
    ) -> (xone_quote_api::Api, Snapshot) {
        self.api_with_rpc_sources(&[rpc.into()], manifest, extra_pool)
    }

    pub fn api_with_rpc_sources(
        &self,
        rpc_urls: &[String],
        manifest: Option<&str>,
        extra_pool: Option<Pool>,
    ) -> (xone_quote_api::Api, Snapshot) {
        let mut c = xone_config::load(
            concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
            "dex-router",
        )
        .unwrap();
        c.token = AUTH.into();
        c.config.routing.max_state_age_ms = 315360000000;
        c.config.routing.max_splits = 1;
        c.config.routing.split_parts = 4;
        c.config.routing.quote_ttl_ms = 60000;
        c.config.api.quote_timeout_ms = 30000;
        c.config.api.requests_per_minute = 10000;
        c.config.chains[1].key = "solana:mainnet-beta".into();
        c.config.chains[1].genesis_hash = self.data["genesis"].as_str().unwrap().into();
        c.config.chains[1].rpc_urls = rpc_urls.to_vec();
        let owner = &c.config.chains[1];
        let owner_service = owner.owner_service.clone();
        let owner_assignment_version = owner.assignment_version;
        if let Some(pool) = &extra_pool {
            let mut chain = owner.clone();
            chain.key = pool.chain_key.clone();
            c.config.chains.push(chain);
        }
        if let Some(path) = manifest {
            c.config.api.solana_runtime_manifest = path.into();
        }
        if manifest.is_some() {
            if let Ok(directory) = std::env::var("XONE_TEST_SUBMISSION_DIR") {
                c.config.api.transaction_submission_enabled = true;
                c.config.api.transaction_receipt_journal = std::path::Path::new(&directory)
                    .join(format!(
                        "{}.ndjson",
                        hash(&json!({"bank": &*self.data, "rpc": rpc_urls[0]})).unwrap()
                    ))
                    .to_str()
                    .unwrap()
                    .into();
                c.config.api.transaction_submission_chains =
                    vec![self.data["pool"]["chain_key"].as_str().unwrap().into()];
                c.config.api.transaction_max_pending = 8;
            }
        }
        let api = xone_quote_api::Api::new(c).unwrap();
        let p: Pool = serde_json::from_value(self.data["pool"].clone()).unwrap();
        let (slot, timestamp) = block_position(&p);
        let s = Snapshot {
            reference: SnapshotRef {
                block: BlockRef {
                    chain_key: p.chain_key.clone(),
                    number_or_slot: slot,
                    timestamp_ms: timestamp * 1000,
                    hash: self.data["genesis"].as_str().unwrap().into(),
                    parent_hash: self.data["blockhash"].as_str().unwrap().into(),
                },
                canonical_epoch: 1,
                journal_seq: 1,
                schema_version: SCHEMA_VERSION,
                online_generation: 1,
                writer_epoch: 1,
                owner_service,
                owner_assignment_version,
                scope_hash: scope_hash(std::slice::from_ref(&p)).unwrap(),
                adapter_set_hash: hash(&[&p.adapter_version]).unwrap(),
            },
            pools: vec![p],
            source: "CONTROLLED_ORIGINAL_SBF_EXECUTION_BANK".into(),
            history_gaps: vec![],
            history_gap_archive: None,
        };
        api.replica.install_baseline(s.clone()).unwrap();
        if let Some(pool) = extra_pool {
            let mut extra_snapshot = s.clone();
            let state = pool.pump.as_ref().unwrap();
            extra_snapshot.reference.block.chain_key = pool.chain_key.clone();
            extra_snapshot.reference.block.number_or_slot = state.slot;
            extra_snapshot.reference.block.timestamp_ms = state.timestamp * 1000;
            extra_snapshot.reference.scope_hash = scope_hash(std::slice::from_ref(&pool)).unwrap();
            extra_snapshot.reference.adapter_set_hash = hash(&[&pool.adapter_version]).unwrap();
            extra_snapshot.pools = vec![pool];
            api.replica.install_baseline(extra_snapshot).unwrap();
        }
        (api, s)
    }
    pub fn request(&self) -> Value {
        let p = &self.data["pool"];
        let reverse = self.data["zeroForOne"]
            .as_bool()
            .map(|v| !v)
            .unwrap_or_else(|| self.data.get("originalSourceTokenAccount").is_some());
        json!({"chainKey":p["chain_key"],"kind":"EXACT_OUT","sellToken":p[if reverse {"token1"}else{"token0"}],"buyToken":p[if reverse {"token0"}else{"token1"}],"buyAmount":self.data["target"],"maxSellAmount":"1000000000000000","caller":self.data["caller"],"recipient":self.data["recipient"],"slippageBps":50,"verification":"FAST"})
    }
    pub fn preparation(&self) -> Value {
        json!({"sourceTokenAccount":self.data["sourceTokenAccount"],"destinationTokenAccount":self.data["destinationTokenAccount"]})
    }
}
pub const COMPUTE_BUDGET: &str = "ComputeBudget111111111111111111111111111111";

// Read the real legacy message passed to getFeeForMessage. The controlled
// cases use one signer and short (<128) account and instruction vectors.
fn priority_message_fee(encoded: &str) -> (u32, u64) {
    let message = STANDARD.decode(encoded).unwrap();
    assert_eq!(&message[..2], &[1, 0]);
    let count = usize::from(message[3]);
    assert!(count < 128);
    let keys = &message[4..4 + count * 32];
    let instructions = &message[4 + count * 32 + 32..];
    assert!((3..=8).contains(&instructions[0]));
    let budget_id = usize::from(instructions[1]);
    let program = &keys[budget_id * 32..(budget_id + 1) * 32];
    assert_eq!(bs58::encode(program).into_string(), COMPUTE_BUDGET);
    assert_eq!(&instructions[2..5], &[0, 5, 2]);
    let units = u32::from_le_bytes(instructions[5..9].try_into().unwrap());
    assert_eq!(&instructions[9..13], &[instructions[1], 0, 9, 3]);
    let price = u64::from_le_bytes(instructions[13..21].try_into().unwrap());
    let priority = (u128::from(units) * u128::from(price)).div_ceil(1_000_000);
    (units, u64::try_from(priority + 5_000).unwrap())
}

// Keep every other slot empty. Link count is independent of slot distance.
fn lineage_depth(mode: &str) -> u64 {
    match mode {
        "lineage_limit" => 32,
        "lineage_over" => 33,
        "lineage_ok" | "lineage_fork" | "lineage_cross" | "lineage_repeat" | "lineage_missing" => 3,
        _ => 0,
    }
}

fn lineage_block(mode: &str, quote: u64, timestamp: u64, requested: u64, anchor: &Value) -> Value {
    let depth = (requested - quote) / 2;
    assert_eq!(requested, quote + 2 * depth);
    assert!((1..=lineage_depth(mode)).contains(&depth));
    if mode == "lineage_missing" && depth == 2 {
        return Value::Null;
    }
    let hash = |level: u64| {
        if level == 0 {
            anchor.clone()
        } else {
            let level = if mode == "lineage_repeat" && level == 3 {
                1
            } else {
                level
            };
            json!(bs58::encode([u8::try_from(150 + level).unwrap(); 32]).into_string())
        }
    };
    let parent = if mode == "lineage_cross" && depth == 1 {
        quote - 1
    } else {
        requested - 2
    };
    let previous = if mode == "lineage_fork" && depth == 2 {
        hash(77)
    } else {
        hash(depth - 1)
    };
    json!({"blockhash":hash(depth),"previousBlockhash":previous,
        "parentSlot":parent,"blockTime":timestamp + depth / 2})
}

impl Bank {
    // The local SBF worker executes at the captured Bank. Model later
    // inclusion separately, leaving its transaction bytes and metadata intact.
    pub fn include_after_preparation(&self) {
        let pool = serde_json::from_value(self.data["pool"].clone()).unwrap();
        let (anchor, _) = block_position(&pool);
        for tx in self.transactions.lock().unwrap().values_mut() {
            tx["slot"] = json!(anchor + 6);
        }
    }
}

pub fn expected_ancestry(prepared: &Value) -> Value {
    let block = &prepared["finalizedBlocks"]["accounts"];
    let slot = block["slot"].as_u64().unwrap();
    let hash = |n: u8| bs58::encode([n; 32]).into_string();
    json!([
        {"slot":slot,"blockhash":block["blockhash"],"parentSlot":block["parentSlot"],
         "previousBlockhash":block["previousBlockhash"]},
        {"slot":slot+2,"blockhash":hash(12),"parentSlot":slot,"previousBlockhash":block["blockhash"]},
        {"slot":slot+4,"blockhash":hash(10),"parentSlot":slot+2,"previousBlockhash":hash(12)}
    ])
}

fn settlement_parent(mode: &str, slot: u64, anchor: u64, timestamp: u64, data: &Value) -> Value {
    let hash = |n: u8| json!(bs58::encode([n; 32]).into_string());
    let (current, previous, parent) = if slot == anchor + 4 {
        (hash(10), hash(12), anchor + 2)
    } else if slot == anchor + 2 {
        let previous = match mode {
            "settlement_gap" => return Value::Null,
            "settlement_fork" => hash(14),
            "candidate_fee_same_bank" => data["blockhash"].clone(),
            _ => data["genesis"].clone(),
        };
        let parent = if mode == "settlement_cross" {
            anchor - 1
        } else {
            anchor
        };
        (hash(12), previous, parent)
    } else {
        // A bad parent slot in the signatures response.
        (hash(19), hash(20), anchor)
    };
    json!({"blockhash":current,"previousBlockhash":previous,"parentSlot":parent,
        "blockTime":timestamp + 1})
}

pub(super) async fn rpc(State(b): State<Bank>, Json(q): Json<Value>) -> Json<Value> {
    let method = q["method"].as_str().unwrap();
    b.calls.lock().unwrap().push(method.into());
    b.requests.lock().unwrap().push(q.clone());
    let mode = b.mode.lock().unwrap().clone();
    let d = &b.data;
    let mut slot = d["pool"]["meteora"]["slot"]
        .as_u64()
        .or_else(|| d["pool"]["raydium_cpmm"]["bank_slot"].as_u64())
        .or_else(|| d["pool"]["orca_whirlpool"]["bank_slot"].as_u64())
        .or_else(|| d["pool"]["raydium_clmm"]["bank_slot"].as_u64())
        .or_else(|| d["pool"]["pump"]["slot"].as_u64())
        .unwrap();
    if mode == "stale" {
        slot -= 1;
    }
    slot += 2 * lineage_depth(&mode);
    if mode == "minimum_context_not_reached" && method == "getMultipleAccounts" {
        return Json(json!({"jsonrpc":"2.0","id":q["id"],"error":{
            "code":-32016,"message":"Minimum context slot has not been reached",
            "data":{"contextSlot":slot - 1}
        }}));
    }
    let result = match method {
        "getBlock" if q["params"][1]["transactionDetails"] == "none" => {
            assert_eq!(q["params"][1]["commitment"], "finalized");
            let pool = serde_json::from_value(d["pool"].clone()).unwrap();
            let (quote_slot, timestamp) = block_position(&pool);
            let requested = q["params"][0].as_u64().unwrap();
            if mode == "missing_finalized_block" {
                Value::Null
            } else if lineage_depth(&mode) > 0 && requested != quote_slot {
                lineage_block(&mode, quote_slot, timestamp, requested, &d["genesis"])
            } else if requested > quote_slot + 1 {
                assert_eq!(q["params"][1]["rewards"], false);
                settlement_parent(&mode, requested, quote_slot, timestamp, d)
            } else if requested == quote_slot + 1 {
                let parent = if mode == "conflicting_account_block" {
                    &d["blockhash"]
                } else {
                    &d["genesis"]
                };
                json!({"blockhash":bs58::encode([88;32]).into_string(),"previousBlockhash":parent,
                    "parentSlot":quote_slot,"blockTime":timestamp + 1})
            } else {
                assert_eq!(requested, quote_slot);
                let candidate_fee = matches!(
                    mode.as_str(),
                    "candidate_fee_same_bank" | "candidate_fee_ahead" | "candidate_single_fee_ahead"
                );
                let blockhash = if mode == "conflicting_quote_block" {
                    json!(bs58::encode([88; 32]).into_string())
                } else {
                    d[if candidate_fee {
                        "blockhash"
                    } else {
                        "genesis"
                    }]
                    .clone()
                };
                let parent = &d[if candidate_fee {
                    "genesis"
                } else {
                    "blockhash"
                }];
                json!({"blockhash":blockhash,"previousBlockhash":parent,
                    "parentSlot":quote_slot - 1,"blockTime":timestamp})
            }
        }
        "getBlockHeight"
            if mode == "preflight_advancing" && q["params"][0]["minContextSlot"] == slot + 5 =>
        {
            json!(999_999_999u64) // Last valid height is inclusive.
        }
        "getBlockHeight"
            if mode.starts_with("post_simulation_")
                && q["params"][0]["minContextSlot"] == slot + 1 =>
        {
            match mode.as_str() {
                "post_simulation_regressed" => json!(999),
                "post_simulation_expired" => json!(1_000_000_000u64),
                _ => json!(1001),
            }
        }
        "getBlockHeight" if mode.starts_with("expiry_") => match mode.as_str() {
            "expiry_boundary" if q["params"][0]["commitment"] == "finalized" => {
                json!(999_999_999u64)
            }
            "expiry_witness" => json!(1_000_000_003u64),
            "expiry_later" => json!(1_000_000_005u64),
            "expiry_regressed" => json!(999_999_999u64),
            _ => json!(1_000_000_000u64),
        },
        "getBlockHeight" => json!(if mode == "expire_after_send"
            && !b.transactions.lock().unwrap().is_empty()
        {
            1_000_000_000u64
        } else {
            1000
        }),
        "isBlockhashValid" => {
            let minimum = &q["params"][1]["minContextSlot"];
            let observed = match mode.as_str() {
                "preflight_advancing" if minimum == slot + 5 => slot + 6,
                "post_simulation_invalid" if minimum == slot + 1 => slot + 1,
                "preflight_advancing" | "preflight_fee_stale" => {
                    assert_eq!(q["params"][1]["minContextSlot"], slot + 1);
                    slot + 2
                }
                mode if mode.starts_with("preflight_") => slot + 1,
                _ => slot,
            };
            let invalid = mode == "post_simulation_invalid" && minimum == slot + 1
                || mode == "expire_after_send" && !b.transactions.lock().unwrap().is_empty();
            json!({"context":{"slot":observed},"value":!invalid})
        }
        "sendTransaction" => {
            if mode == "preflight_advancing" {
                assert_eq!(q["params"][1]["minContextSlot"], slot + 6);
            }
            let encoded = q["params"][0].as_str().unwrap();
            let wire = STANDARD.decode(encoded).unwrap();
            let signature = bs58::encode(&wire[1..65]).into_string();
            if !b.transactions.lock().unwrap().contains_key(&signature) {
                if mode == "expire_after_send" {
                    b.transactions
                        .lock()
                        .unwrap()
                        .insert(signature.clone(), json!({"dropped":true}));
                } else {
                    let mut tx = wallet_worker(&b, "execute", encoded, &mode).await;
                    if mode == "preflight_advancing" {
                        tx["slot"] = (slot + 6).into();
                    }
                    b.transactions.lock().unwrap().insert(signature.clone(), tx);
                }
            }
            if mode == "send_uncertain" {
                return Json(
                    json!({"jsonrpc":"2.0","id":q["id"],"error":{"code":-32000,"message":"controlled response lost after execution"}}),
                );
            }
            json!(signature)
        }
        // Hide the executed transaction temporarily to exercise late recovery.
        "getSignatureStatuses" if mode.starts_with("expiry_") && mode != "expiry_visible" => {
            let observed = match mode.as_str() {
                "expiry_witness" => slot + 2,
                "expiry_later" => slot + 4,
                "expiry_stale" => slot - 1,
                _ => slot,
            };
            json!({"context":{"slot":observed},"value":[null]})
        }
        "getSignatureStatuses" => {
            let values=q["params"][0].as_array().unwrap().iter().map(|s|{
                let ledger=b.transactions.lock().unwrap();let tx=ledger.get(s.as_str().unwrap());
                if mode=="failure_disappeared" { Value::Null } else if let Some(tx)=tx.filter(|v|v["dropped"]!=true){json!({"slot":tx["slot"],"confirmations":Value::Null,"confirmationStatus":if mode=="submit_pending"||mode=="failure_processed"{"processed"}else if mode=="submit_confirmed"||mode=="failure_confirmed"{"confirmed"}else{"finalized"},"err":if mode=="failure_error_type"{json!(false)}else{tx["meta"]["err"].clone()}})}else{Value::Null}
            }).collect::<Vec<_>>();
            let context_slot = if mode == "preflight_advancing" {
                slot + 6
            } else {
                values
                    .iter()
                    .filter_map(|v| v["slot"].as_u64())
                    .max()
                    .unwrap_or(slot)
                    .max(slot)
            };
            json!({"context":{"slot":context_slot},"value":values})
        }
        "getBlock" => {
            let n = q["params"][0].as_u64().unwrap();
            assert_eq!(
                q["params"],
                json!([n, {"commitment":"finalized","transactionDetails":"signatures",
                    "rewards":false,"maxSupportedTransactionVersion":0}])
            );
            // The ledger supplies the actual executed signatures. Model a
            // skipped slot and other transactions on either side of them.
            let mut signatures = vec![bs58::encode([7; 64]).into_string()];
            for (key, tx) in b.transactions.lock().unwrap().iter() {
                if tx["slot"] == n {
                    signatures.push(key.clone());
                }
            }
            signatures.push(bs58::encode([8; 64]).into_string());
            let missing = mode == "block_missing" || signatures.len() == 2;
            let mut block = json!({
                "blockhash":bs58::encode([9; 32]).into_string(),
                "previousBlockhash":bs58::encode([10; 32]).into_string(),
                "parentSlot":n-2,
            });
            match mode.as_str() {
                "block_fork" => block["blockhash"] = bs58::encode([11; 32]).into_string().into(),
                "block_parent" => {
                    block["previousBlockhash"] = bs58::encode([11; 32]).into_string().into()
                }
                "block_parent_slot" => block["parentSlot"] = (n - 1).into(),
                "block_bad_parent" => block["parentSlot"] = n.into(),
                "block_same_hash" => block["previousBlockhash"] = block["blockhash"].clone(),
                "block_bad_hash" => block["blockhash"] = bs58::encode([9; 31]).into_string().into(),
                "block_order" => {
                    let last = signatures.len() - 1;
                    signatures.swap(0, last);
                }
                "block_absent" => signatures.truncate(1),
                "block_duplicate" => signatures.push(signatures[1].clone()),
                "block_other_duplicate" => signatures.push(signatures[0].clone()),
                "block_bad_signature" => signatures[0] = bs58::encode([7; 63]).into_string(),
                _ => {}
            }
            block["signatures"] = json!(signatures);
            if missing {
                Value::Null
            } else {
                block
            }
        }
        "getTransaction" if mode == "expiry_unavailable" => {
            return Json(json!({"jsonrpc":"2.0","id":q["id"]}));
        }
        "getTransaction" if mode.starts_with("expiry_") && mode != "expiry_only_tx" => Value::Null,
        "getTransaction" => {
            let mut tx = b
                .transactions
                .lock()
                .unwrap()
                .get(q["params"][0].as_str().unwrap())
                .cloned()
                .unwrap_or(Value::Null);
            if mode == "receipt_missing" {
                tx = Value::Null;
            }
            if mode.starts_with("failure_") && !tx.is_null() {
                match mode.as_str() {
                    "failure_missing" => tx = Value::Null,
                    "failure_meta_missing" => {
                        tx.as_object_mut().unwrap().remove("meta");
                    }
                    "failure_fee_missing" => {
                        tx["meta"].as_object_mut().unwrap().remove("fee");
                    }
                    "failure_tokens_missing" => {
                        tx["meta"]
                            .as_object_mut()
                            .unwrap()
                            .remove("postTokenBalances");
                    }
                    "failure_wire" => tx["transaction"][0] = "wrong".into(),
                    "failure_slot" => tx["slot"] = (slot + 1).into(),
                    "failure_fee" => tx["meta"]["fee"] = 1.into(),
                    "failure_fee_type" => tx["meta"]["fee"] = "5000".into(),
                    "failure_payer" => tx["meta"]["postBalances"][0] = 0.into(),
                    "failure_other_native" => tx["meta"]["postBalances"][1] = 1.into(),
                    "failure_balance_length" => {
                        tx["meta"]["postBalances"].as_array_mut().unwrap().pop();
                    }
                    "failure_meta_success" => tx["meta"]["err"] = Value::Null,
                    "failure_meta_error" => tx["meta"]["err"] = false.into(),
                    "failure_error_type" => tx["meta"]["err"] = false.into(),
                    "failure_token_amount" => {
                        tx["meta"]["postTokenBalances"][0]["uiTokenAmount"]["amount"] = "1".into()
                    }
                    "failure_token_owner" => {
                        tx["meta"]["postTokenBalances"][0]["owner"] =
                            d["sourceTokenAccount"].clone()
                    }
                    "failure_token_duplicate" => {
                        let t = tx["meta"]["postTokenBalances"][0].clone();
                        tx["meta"]["postTokenBalances"]
                            .as_array_mut()
                            .unwrap()
                            .push(t);
                    }
                    "failure_token_omit_both" => {
                        tx["meta"]["preTokenBalances"] = json!([]);
                        tx["meta"]["postTokenBalances"] = json!([]);
                    }
                    _ => {}
                }
            }
            if mode == "receipt_mismatch" && !tx.is_null() {
                let values = tx["meta"]["postTokenBalances"].as_array_mut().unwrap();
                if let Some(value) = values.iter_mut().find(|v| v["owner"] == d["recipient"]) {
                    value["uiTokenAmount"]["amount"] = "0".into();
                }
            }
            tx
        }
        "simulateTransaction" => {
            let worker_mode = if mode == "preflight_simulation_mismatch" {
                "simulation_mismatch"
            } else {
                mode.as_str()
            };
            let input =
                serde_json::to_vec(&json!({"bank":&*b.data,"rpc":q,"mode":worker_mode})).unwrap();
            let mut child = sbf_python();
            child
                .arg(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/../../test/tools/solana_prepare_simulation_worker.py"
                ))
                .kill_on_drop(true)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped());
            let mut child = child.spawn().unwrap();
            let mut stdin = child.stdin.take().unwrap();
            use tokio::io::AsyncWriteExt;
            stdin.write_all(&input).await.unwrap();
            drop(stdin);
            let output =
                tokio::time::timeout(std::time::Duration::from_secs(12), child.wait_with_output())
                    .await
                    .unwrap()
                    .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let mut response: Value = serde_json::from_slice(&output.stdout).unwrap();
            if mode == "preflight_advancing" {
                assert_eq!(q["params"][1]["minContextSlot"], slot + 4);
                response["context"]["slot"] = (slot + 5).into();
            }
            if mode.starts_with("post_simulation_") {
                response["context"]["slot"] = (slot + 1).into();
            }
            if mode == "preflight_simulation_mismatch" {
                response["context"]["slot"] = (slot + 1).into();
            }
            if mode == "preflight_simulation_stale" {
                response["context"]["slot"] = (slot - 1).into();
            }
            response
        }
        "getMinimumBalanceForRentExemption" => {
            let size = q["params"][0].as_u64().unwrap();
            assert!(matches!(size, 165 | 182));
            json!((128 + size) * 6960)
        }
        "getGenesisHash" => {
            if mode == "wrong_chain" {
                json!("wrong-chain")
            } else {
                d["genesis"].clone()
            }
        }
        "getMultipleAccounts" => {
            let advances = matches!(
                mode.as_str(),
                "next_finalized_account_block" | "conflicting_account_block"
            );
            let values = q["params"][0]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    let key = id.as_str().unwrap();
                    let mut a = d["accounts"].get(key).cloned().unwrap_or(Value::Null);
                    if key=="SysvarRent111111111111111111111111111111111" && a.is_null(){a=json!({"owner":"Sysvar1111111111111111111111111111111111111","executable":false,"lamports":1,"data":["MBsAAAAAAAAAAAAAAADwPzI=","base64"]});}

                    if (mode == "missing_destination" && id == &d["destinationTokenAccount"])
                        || (mode == "missing_source" && id == &d["sourceTokenAccount"])
                    {
                        return Value::Null;
                    }
                    if mode=="changed_orca_oracle" && id==&d["pool"]["orca_whirlpool"]["oracle"] {a=json!({"owner":"11111111111111111111111111111111","executable":false,"lamports":1,"data":["AA==","base64"]});}
                    if mode=="missing_rayclmm_extension" && id==&d["pool"]["raydium_clmm"]["bitmap_extension"]["address"] {return Value::Null;}
                    if mode=="missing_rayclmm_observation" && id==&d["pool"]["raydium_clmm"]["observation"] {return Value::Null;}
                    if mode=="missing_orca_adaptive_oracle" && id==&d["pool"]["orca_whirlpool"]["oracle"] {return Value::Null;}
                    if mode=="temporary_occupied" && id!=&d["pool"]["orca_whirlpool"]["oracle"] && a.is_null() && key!=d["sourceTokenAccount"].as_str().unwrap() && key!=d["destinationTokenAccount"].as_str().unwrap() {a=json!({"owner":"11111111111111111111111111111111","executable":false,"lamports":1,"data":["","base64"]});}
                    if !a.is_null() {
                        let mut raw = STANDARD.decode(a["data"][0].as_str().unwrap()).unwrap();
                        if (advances || lineage_depth(&mode) > 0)
                            && key == "SysvarC1ock11111111111111111111111111111111"
                        {
                            raw[..8].copy_from_slice(&(slot + u64::from(advances)).to_le_bytes());
                        }
                        if mode == "changed_clock"
                            && key == "SysvarC1ock11111111111111111111111111111111"
                        {
                            raw[32] ^= 1;
                        }
                        if raw.len() >= 165 && (id == &d["sourceTokenAccount"] || (d["sourceTokenAccount"] == d["caller"] && id == &d["destinationTokenAccount"])) {
                            if mode == "frozen" {
                                raw[108] = 2;
                            }
                            if mode == "insufficient" {
                                if raw[109..113]==[1,0,0,0]{a["lamports"]=json!(u64::from_le_bytes(raw[113..121].try_into().unwrap()));}
                                raw[64..72].fill(0);
                            }
                            if mode == "wrong_owner" {
                                a["owner"] = json!("11111111111111111111111111111111");
                            }
                        }
                        if mode == "changed_token2022_program" && id == &d["pool"]["meteora"]["token2022"]["programdata"] {raw[45] ^= 1;}
                        if mode == "changed_token2022_mint" && id == &d["pool"]["token0"] {raw[258] ^= 1;}
                        if mode == "changed_epoch" && key == "SysvarC1ock11111111111111111111111111111111" {raw[16] ^= 1;}
                        if mode=="changed_pump_fee_program" && id==&d["pool"]["pump"]["fee_programdata"] {raw[45]^=1;}
                        if mode=="changed_rayclmm_extension" && id==&d["pool"]["raydium_clmm"]["bitmap_extension"]["address"] {raw[40]^=1;}
                        if mode=="changed_rayclmm_seed" && id==&d["pool"]["pool_id"] {raw[391]^=1;}
                        if mode=="changed_rayclmm_dynamic" && id==&d["pool"]["pool_id"] {raw[1096]^=1;}
                        if mode=="changed_rayclmm_dynamic_reserved" && id==&d["pool"]["pool_id"] {raw[1130]^=1;}
                        if mode=="changed_rayclmm_array" && id==&d["pool"]["raydium_clmm"]["tick_arrays"][0]["address"] {raw[44]^=1;}
                        if mode=="changed_rayclmm_order" && id==&d["pool"]["raydium_clmm"]["tick_arrays"][0]["address"] {raw[44+168+124]^=1;}
                        if mode=="changed_rayclmm_version" && id==&d["pool"]["pool_id"] {raw[273]^=1;}
                        if mode=="changed_rayclmm_observation" && id==&d["pool"]["raydium_clmm"]["observation"] {raw[19]^=1;}
                        if mode=="changed_rayclmm_config" && id==&d["pool"]["raydium_clmm"]["amm_config"] {raw[47]^=1;}
                        if mode=="changed_rayclmm_mint" && id==&d["pool"]["token0"] {raw[44]^=1;}
                        if mode=="underbacked_rayclmm_vault" && id==&d["pool"]["raydium_clmm"]["vault0"] {a["lamports"]=json!(u64::from_le_bytes(raw[113..121].try_into().unwrap())+u64::from_le_bytes(raw[64..72].try_into().unwrap())-1);}
                        if mode=="changed_rayclmm_budget" && key=="ComputeBudget111111111111111111111111111111" {raw[0]^=1;}
                        if mode=="changed_rayclmm_token2022_program" {
                            let token_program=STANDARD.decode(d["accounts"]["TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb"]["data"][0].as_str().unwrap()).unwrap();
                            if key==xone_domain::meteora::key(&token_program,4){raw[45]^=1;}
                        }
                        if mode=="changed_rayclmm_memo" && id=="MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr" {raw[0]^=1;}
                        if id==&d["pool"]["orca_whirlpool"]["oracle"] {
                            if mode=="changed_orca_adaptive_filter" {raw[48]^=1;}
                            if mode=="changed_orca_adaptive_reserved" {raw[253]^=1;}
                            if mode=="changed_orca_adaptive_binding" {raw[8]^=1;}
                        }
                        if mode == "changed_orca_array" && id == &d["pool"]["orca_whirlpool"]["tick_arrays"][0]["address"] { raw[12] ^= 1; }
                        if mode == "changed_orca_config" && id == &d["pool"]["orca_whirlpool"]["whirlpools_config"] {raw[106] = 2;}
                        if mode == "changed_orca_mint" && id == &d["pool"]["token0"] {raw[44] ^= 1;}
                        if mode == "underbacked_orca_vault" && id == &d["pool"]["orca_whirlpool"]["vault0"] {a["lamports"]=json!(u64::from_le_bytes(raw[113..121].try_into().unwrap())+u64::from_le_bytes(raw[64..72].try_into().unwrap())-1);}
                        if mode == "changed_orca_budget" && key == "ComputeBudget111111111111111111111111111111" {raw[0] ^= 1;}
                        if mode == "changed_pool" && id == &d["pool"]["pool_id"] {
                            raw[76] ^= 1;
                        }
                        if mode == "changed_program" && (id == &d["pool"]["raydium_clmm"]["programdata"] || id == &d["pool"]["orca_whirlpool"]["programdata"] || id == &d["pool"]["meteora"]["programdata"] || id==&d["pool"]["raydium_cpmm"]["programdata"] || id==&d["pool"]["pump"]["programdata"]) {
                            raw[45] ^= 1;
                        }
                        if mode == "wrap_balance" && id == &d["caller"] {
                            a["lamports"] = json!(2045000);
                        }
                        if mode == "rent_balance" && id == &d["caller"] {
                            a["lamports"] = json!(6000);
                        }
                        if mode=="changed_system_program" && key=="11111111111111111111111111111111" {a["owner"]=json!("11111111111111111111111111111111");}
                        if mode == "changed_associated_program"
                            && key == "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL"
                        {
                            raw[0] ^= 1;
                        }
                        if mode == "fee_balance" && id == &d["caller"] {
                            a["lamports"] = json!(0);
                        }
                        a["data"][0] = STANDARD.encode(raw).into();
                    }
                    a
                })
                .collect::<Vec<_>>();
            let observed = if mode == "preflight_advancing" {
                assert_eq!(q["params"][1]["minContextSlot"], slot + 3);
                slot + 4
            } else if mode == "preflight_account_stale" {
                slot - 1
            } else if matches!(
                mode.as_str(),
                "preflight_simulation_stale" | "preflight_simulation_mismatch"
            ) {
                slot + 1
            } else {
                slot + u64::from(advances)
            };
            json!({"context":{"slot":observed},"value":values})
        }
        "getLatestBlockhash" => {
            let advances = matches!(
                mode.as_str(),
                "next_finalized_account_block" | "conflicting_account_block"
            );
            json!({"context":{"slot":slot + u64::from(advances)},"value":{"blockhash":d["blockhash"],"lastValidBlockHeight":999999999}})
        }
        "getFeeForMessage" => {
            if matches!(mode.as_str(), "preflight_advancing" | "preflight_fee_stale") {
                assert_eq!(q["params"][1]["minContextSlot"], slot + 2);
            }
            let observed = match mode.as_str() {
                "fee_context_ahead"
                | "candidate_fee_ahead"
                | "next_finalized_account_block"
                | "conflicting_account_block" => slot + 1,
                "preflight_advancing" => slot + 3,
                "preflight_account_stale"
                | "preflight_simulation_stale"
                | "preflight_fee_changed"
                | "preflight_simulation_mismatch" => slot + 1,
                "preflight_fee_stale" => slot + 1,
                _ => slot,
            };
            let mut response = json!({"context":{"slot":observed},"value":if mode=="expired_blockhash"{Value::Null}else if mode=="preflight_fee_changed"{json!(5001)}else{json!(5000)}});
            if d["priorityMessageFees"] == true {
                let (units, total) = priority_message_fee(q["params"][0].as_str().unwrap());
                response["value"] = total.into();
                if mode == "candidate_single_fee_ahead" && units == 200_000 {
                    response["context"]["slot"] = (slot + 1).into();
                }
            }
            if mode == "preflight_fee_missing" {
                response.as_object_mut().unwrap().remove("context");
            }
            if mode == "preflight_fee_string" {
                response["context"]["slot"] = observed.to_string().into();
            }
            response
        }
        _ => Value::Null,
    };
    if mode == "ready"
        && d["pool"]["protocol"] == "raydium-cpmm-creator"
        && d.get("fundingScenario").is_some()
    {
        if let Ok(folder) = std::env::var("XONE_RAYDIUM_FUNDING_RPC_DIR") {
            let record = json!({"scenario":d["fundingScenario"],"chainKey":d["pool"]["chain_key"],"genesisHash":d["genesis"],"request":q,"response":{"jsonrpc":"2.0","id":q["id"],"result":result}});
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                std::path::Path::new(&folder).join(format!(
                    "{}-{}.json",
                    method,
                    hash(&record).unwrap()
                )),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
    }
    if mode == "ready"
        && d.get("executionScenario").is_some()
        && xone_domain::raydium_clmm::supports_classic_profile(
            d["pool"]["protocol"].as_str().unwrap(),
        )
    {
        if let Ok(folder) = std::env::var(
            if d["pool"]["raydium_clmm"]["bitmap_extension"].is_object() {
                "XONE_RAYCLMM_ADVANCED_EXECUTION_RPC_DIR"
            } else {
                "XONE_RAYCLMM_EXECUTION_RPC_DIR"
            },
        ) {
            let record = json!({"scenario":d["executionScenario"],"chainKey":d["pool"]["chain_key"],"genesisHash":d["genesis"],"request":q,"response":{"jsonrpc":"2.0","id":q["id"],"result":result}});
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                std::path::Path::new(&folder).join(format!(
                    "{}-{}.json",
                    method,
                    hash(&record).unwrap()
                )),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
    }

    if mode == "ready"
        && d.get("executionScenario").is_some()
        && xone_domain::orca::supports_classic_profile(d["pool"]["protocol"].as_str().unwrap())
    {
        let variable = if d["pool"]["orca_whirlpool"]["adaptive"].is_object() {
            "XONE_ORCA_ADAPTIVE_EXECUTION_RPC_DIR"
        } else {
            "XONE_ORCA_EXECUTION_RPC_DIR"
        };
        if let Ok(folder) = std::env::var(variable) {
            let record = json!({"scenario":d["executionScenario"],"chainKey":d["pool"]["chain_key"],"genesisHash":d["genesis"],"request":q,"response":{"jsonrpc":"2.0","id":q["id"],"result":result}});
            std::fs::create_dir_all(&folder).unwrap();
            std::fs::write(
                std::path::Path::new(&folder).join(format!(
                    "{}-{}.json",
                    method,
                    hash(&record).unwrap()
                )),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        }
    }
    Json(json!({"jsonrpc":"2.0","id":q["id"],"result":result}))
}

pub async fn wallet_worker(bank: &Bank, operation: &str, transaction: &str, mode: &str) -> Value {
    use tokio::io::AsyncWriteExt;
    let mut command = sbf_python();
    command
        .arg(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/tools/solana_wallet_worker.py"
        ))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let payload = json!({
        "bank": &*bank.data, "operation": operation, "transaction": transaction,
        "mode": mode, "includeTokenProgram": true,
    });
    stdin
        .write_all(&serde_json::to_vec(&payload).unwrap())
        .await
        .unwrap();
    drop(stdin);
    let output = tokio::time::timeout(std::time::Duration::from_secs(12), child.wait_with_output())
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}
