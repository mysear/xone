//! Real HTTP handler against a controlled BSC node. The RPC verifies the
//! submitted calldata; it does not claim execution or broadcast.
mod rollup;
mod rollup_node;

use crate::Api;
use axum::{
    body::{to_bytes, Body},
    extract::State,
    http::{Request, StatusCode},
    routing::post,
    Json, Router,
};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    process::Command,
    sync::{Arc, Mutex},
};
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, v2_swap::*, Pool, Snapshot};
use xone_execution_plan::pancake_v3::GENESIS;

const PAIR: &str = "0x16b9a82891338f9ba80e2d6970fdda79d1eb0dae";
const A: &str = "0x55d398326f99059ff775485246999027b3197955";
const B: &str = "0xbb4cdb9cbd36b01bd1cbaebf2de08d9173bc095c";
const WETH: &str = "0x4200000000000000000000000000000000000006";
const USDC: &str = "0x833589fcd6edb6e08f4c7c32d4f71b54bda02913";
// Only fixture exports may opt into an ephemeral test wallet's public address.
fn caller() -> &'static str {
    static ADDRESS: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ADDRESS.get_or_init(|| {
        let default = "0x0000000000000000000000000000000000000033";
        if std::env::var_os("XONE_DIRECT_V2_FIXTURE_DIR").is_none() {
            return default.into();
        }
        let address =
            std::env::var("XONE_DIRECT_V2_TEST_CALLER").unwrap_or_else(|_| default.into());
        xone_domain::protocols::validate_address(&address).unwrap();
        assert!(![
            A,
            B,
            WETH,
            USDC,
            PAIR,
            EXECUTOR,
            RECIPIENT,
            PANCAKE_FACTORY,
            xone_domain::singleton::ZERO_ADDRESS
        ]
        .contains(&address.as_str()));
        address
    })
}
const RECIPIENT: &str = "0x0000000000000000000000000000000000000034";
const EXECUTOR: &str = "0x0000000000000000000000000000000000000035";
const TENANT: &str = "controlled-direct-v2-quote-only";

fn layouts(
    pins: &std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, xone_config::DirectV2TokenStorageLayout> {
    pins.iter()
        .map(|(token, pin)| {
            let (balance_slot, allowance_slot) = match token.as_str() {
                A => (0, 1),
                B | WETH => (3, 4),
                USDC => (9, 10),
                _ => panic!("unknown fixture token"),
            };
            (
                token.clone(),
                xone_config::DirectV2TokenStorageLayout {
                    code_sha256: pin.clone(),
                    balance_slot,
                    allowance_slot,
                },
            )
        })
        .collect()
}

fn snapshot() -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../../test/fixtures/evm/baseline.json")).unwrap();
    let block = &mut s.reference.block;
    block.chain_key = "evm:56".into();
    let p: Pool=serde_json::from_value(json!({
        "chain_key":block.chain_key,"protocol":"pancake-v2","adapter_version":"pancake-v2/core-1",
        "pool_id":PAIR,"token0":A,"token1":B,"token_behavior":"standard",
        "fee_numerator":25,"fee_denominator":10000,"reserve0":"1000000","reserve1":"2000000",
        "v2":{"factory":PANCAKE_FACTORY,"code_sha256":PANCAKE_PAIR_CODE_SHA256,
        "swap":{"raw_balance0":"1000000","raw_balance1":"2000000","block_timestamp_last":block.timestamp_ms/1000-2,
        "price0_cumulative_last":"0","price1_cumulative_last":"0","unlocked":true,
        "factory_code_sha256":PANCAKE_FACTORY_CODE_SHA256,"bank_block_number":block.number_or_slot,
        "bank_block_hash":block.hash,"bank_unix_timestamp":block.timestamp_ms/1000}}
    })).unwrap();
    s.reference.adapter_set_hash = hash(&[&p.adapter_version]).unwrap();
    s.pools = vec![p];
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    s
}

fn digest(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

fn deployment_record(id: &str, block: u64, name: &str) -> Value {
    let archive = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/fixtures/deployment-catalog/evidence")
        .join(format!("{id}-exact-source-{block}.tar.gz"));
    // The original archive retains its capture-time member names.
    let member = format!("integration/test/source/deployment-catalog/metadata-exact/{id}/{name}");
    let output = Command::new("tar")
        .arg("-xOf")
        .arg(archive)
        .arg(member)
        .output()
        .unwrap();
    assert!(output.status.success(), "missing {id} evidence for {name}");
    serde_json::from_slice(&output.stdout).unwrap()
}

// The factory embeds the pair creation code, including the complete runtime.
// Pin both before serving.
fn runtimes() -> (String, String) {
    let compiled = deployment_record("bsc-pancake-v2", 136183024, "compiled-artifact.json");
    let bytes = hex::decode(
        compiled["evm"]["deployedBytecode"]["object"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(digest(&bytes), PANCAKE_FACTORY_CODE_SHA256);
    let pair = &bytes[3969..18950];
    assert_eq!(digest(pair), PANCAKE_PAIR_CODE_SHA256);
    (
        format!("0x{}", hex::encode(&bytes)),
        format!("0x{}", hex::encode(pair)),
    )
}

struct Node {
    factory: String,
    pair: String,
    header: Value,
    allowance: u64,
    swaps: Vec<Value>,
    on_swap: Option<Box<dyn FnOnce() + Send>>,
}

fn address_word(a: &str) -> String {
    format!("{:0>64}", &a[2..])
}

impl Node {
    fn call(&mut self, call: &Value) -> Value {
        let to = call["to"].as_str().unwrap();
        let data = call["data"].as_str().unwrap();
        if to == EXECUTOR {
            assert_eq!(call["from"], caller());
            assert!(data.starts_with("0x8fa8cf48"));
            self.swaps.push(call.clone());
            if let Some(change) = self.on_swap.take() {
                change();
            }
            return json!("0x");
        }
        let word = match (to, data) {
            (PAIR, "0xc45a0155") => address_word(PANCAKE_FACTORY),
            (PAIR, "0x0dfe1681") => address_word(A),
            (PAIR, "0xd21220a7") => address_word(B),
            (PAIR, "0x5909c0d5" | "0x5a3d5493") => "0".repeat(64),
            (PAIR, "0x0902f1ac") => {
                let ts = u64::from_str_radix(&self.header["timestamp"].as_str().unwrap()[2..], 16)
                    .unwrap();
                format!("{:064x}{:064x}{:064x}", 1_000_000, 2_000_000, ts - 2)
            }
            (A | B, _) if data == format!("0x70a08231{}", address_word(PAIR)) => {
                format!("{:064x}", if to == A { 1_000_000 } else { 2_000_000 })
            }
            (A | B, _) if data == format!("0x70a08231{}", address_word(caller())) => {
                format!("{:064x}", 50_000)
            }
            (A | B, _)
                if data
                    == format!(
                        "0xdd62ed3e{}{}",
                        address_word(caller()),
                        address_word(EXECUTOR)
                    ) =>
            {
                format!("{:064x}", self.allowance)
            }
            _ => panic!("unexpected contract read {to} {data}"),
        };
        json!(format!("0x{word}"))
    }
}

async fn rpc(State(node): State<Arc<Mutex<Node>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut node = node.lock().unwrap();
    let params = &req["params"];
    let anchor = params.as_array().unwrap().last().unwrap_or(&Value::Null);
    if anchor.is_object() {
        assert_eq!(anchor["requireCanonical"], true);
        if anchor["blockHash"] != node.header["hash"] {
            return Json(
                json!({"id":req["id"],"jsonrpc":"2.0","error":{"code":-32000,"message":"unknown block"}}),
            );
        }
    }
    let result = match req["method"].as_str().unwrap() {
        "eth_chainId" => json!("0x38"),
        "eth_getBlockByNumber" if params[0] == "0x0" => json!({"hash":GENESIS,"number":"0x0"}),
        "eth_getBlockByNumber" => {
            assert_eq!(params[0], node.header["number"]);
            node.header.clone()
        }
        "eth_getCode" => match params[0].as_str().unwrap() {
            PANCAKE_FACTORY => json!(node.factory),
            PAIR => json!(node.pair),
            A | B => json!("0x6001"),
            EXECUTOR => json!("0x6002"),
            address if address == caller() => json!("0x"),
            _ => panic!("unknown code address"),
        },
        "eth_getStorageAt" => json!(format!("0x{:064x}", 1)),
        "eth_getTransactionCount" => json!("0x1"),
        "eth_getBalance" => json!("0xde0b6b3a7640000"),
        "eth_call" => node.call(&params[0]),
        m => panic!("unexpected method {m}"),
    };
    Json(json!({"id":req["id"],"jsonrpc":"2.0","result":result}))
}

fn api(s: Snapshot, url: String, configured: bool) -> Api {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "controlled-direct-v2-test".into();
    config.config.api.auth_token.clone_from(&config.token);
    config.config.api.tenants.insert(
        "observer".into(),
        xone_config::TenantPolicy {
            auth_token: TENANT.into(),
            allowed_chains: vec!["evm:56".into()],
            allowed_sources: vec![s.source.clone()],
            allowed_liquidity_sources: vec!["local-amm".into()],
            allowed_modes: vec!["EXACT_IN".into(), "EXACT_OUT".into()],
            allowed_verifications: vec!["FAST".into()],
            quote_requests_per_minute: 60,
            quote_mode_requests_per_minute: None,
            simulation_requests_per_minute: 30,
        },
    );
    config.config.routing.max_state_age_ms = 315360000000;
    config.config.routing.quote_ttl_ms = 30000;
    config.config.chains[0].key = "evm:56".into();
    config.config.chains[0].genesis_hash = GENESIS.into();
    config.config.chains[0].rpc_urls = vec![url];
    if configured {
        let pins = [
            (A.into(), digest(&[0x60, 1])),
            (B.into(), digest(&[0x60, 1])),
        ]
        .into();
        config.config.api.direct_v2_preparation.insert(
            "evm:56".into(),
            xone_config::DirectV2PreparationConfig {
                executor: EXECUTOR.into(),
                executor_code_sha256: digest(&[0x60, 2]),
                token_storage_layouts: layouts(&pins),
                token_code_sha256: pins,
                max_allowance_code_sha256: [(A.into(), digest(&[0x60, 1]))].into(),
                pool_code_sha256: [(PAIR.into(), PANCAKE_PAIR_CODE_SHA256.into())].into(),
                factory_code_sha256: PANCAKE_FACTORY_CODE_SHA256.into(),
                op_oracle_code_sha256: None,
            },
        );
    }
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(s).unwrap();
    api
}

async fn quote(api: &Api, chain: &str, sell: &str, buy: &str, exact_out: bool) -> Value {
    let mut request = json!({"chainKey":chain,"caller":caller(),"recipient":RECIPIENT,
        "sellToken":sell,"buyToken":buy,"slippageBps":50,"verification":"FAST",
        "constraints":{"maxHops":1}});
    if exact_out {
        request["kind"] = "EXACT_OUT".into();
        request["buyAmount"] = "10000".into();
        request["maxSellAmount"] = "50000".into();
        api.quote_exact_out(serde_json::from_value(request).unwrap())
            .await
            .unwrap()
    } else {
        request["kind"] = "EXACT_IN".into();
        request["sellAmount"] = "10000".into();
        api.quote(serde_json::from_value(request).unwrap())
            .await
            .unwrap()
    }
}

async fn prepare(api: &Api, id: &str, authorized: bool, fees: &Value) -> (StatusCode, Value) {
    prepare_as(
        api,
        id,
        authorized.then_some(api.config.token.as_str()),
        fees,
    )
    .await
}

async fn prepare_as(api: &Api, id: &str, token: Option<&str>, fees: &Value) -> (StatusCode, Value) {
    let mut request = Request::post(format!("/v1/quotes/{id}/prepare-direct-v2"))
        .header("content-type", "application/json");
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let response = api
        .handler()
        .oneshot(request.body(Body::from(fees.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

fn fees() -> Value {
    json!({"gas_limit":"500000","max_fee_per_gas":"3000000000","max_priority_fee_per_gas":"1000000000","max_network_fee":"1500000000000000"})
}

async fn options(api: &Api, token: &str, visible: bool) -> Value {
    let req = Request::get("/v1/quote-options")
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let res = api.handler().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let data: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), 2 << 20).await.unwrap()).unwrap();
    let config = &api.config.config;
    let chain = &config.chains[0].key;
    let view = api.replica.view(chain).unwrap();
    let pair = &view.pools[0];
    let pool = &data["chains"][0]["pools"][0];
    // Confirm the pool is visible, even when preparation is withheld.
    assert_eq!(pool["poolId"], pair.pool_id);
    assert_eq!(pool["available"], true);
    let execution = &pool["execution"];
    if visible {
        assert_eq!(execution["directV2Preparation"], true);
        assert_eq!(
            execution["directV2PreparationEndpoint"],
            "/v1/quotes/{id}/prepare-direct-v2"
        );
        let cfg = &config.api.direct_v2_preparation[chain];
        let mut pins = json!({});
        let mut modes = json!({});
        for address in [pair.token0.as_str(), pair.token1.as_str()] {
            pins[address] = json!(cfg.token_code_sha256[address]);
            modes[address] = if cfg.max_allowance_code_sha256.contains_key(address) {
                "PRESERVE_MAX"
            } else {
                "DECREMENT"
            }
            .into();
        }
        if chain != "evm:56" {
            assert_eq!(
                execution["directV2Router"]["opOracleCodeSha256"],
                digest(&[0x60, 6])
            );
        }
        let deployment = xone_routing::exact_out::volatile_deployment(chain);
        let expected_layouts = if pair.token0 == WETH {
            assert_eq!(pair.token1, USDC);
            json!({
                (WETH):{"codeSha256":pins[WETH],"balanceSlot":3,"allowanceSlot":4},
                (USDC):{"codeSha256":pins[USDC],"balanceSlot":9,"allowanceSlot":10}
            })
        } else {
            json!({
                (A):{"codeSha256":digest(&[0x60,1]),"balanceSlot":0,"allowanceSlot":1},
                (B):{"codeSha256":digest(&[0x60,1]),"balanceSlot":3,"allowanceSlot":4}
            })
        };
        assert_eq!(
            execution["directV2Router"],
            json!({
                "executor":{"chain_key":chain,"target":cfg.executor,"code_sha256":cfg.executor_code_sha256},
                "genesisHash":config.chains[0].genesis_hash,
                "factory":deployment.map_or(PANCAKE_FACTORY, |d| d.0),
                "implementation":deployment.map(|d| d.1),
                "implementationCodeSha256":pair.stable.as_ref().map(|state| &state.implementation_code_sha256),
                "poolStateHash":hash(pair).unwrap(),
                "poolCodeSha256":cfg.pool_code_sha256[&pair.pool_id],
                "factoryCodeSha256":cfg.factory_code_sha256,
                "opOracleCodeSha256":cfg.op_oracle_code_sha256,
                "tokenCodeSha256":pins,
                "tokenStorageLayouts":expected_layouts,
                "allowanceModes":modes
            })
        );
    } else {
        assert!(execution.get("directV2Preparation").is_none());
        assert!(execution.get("directV2PreparationEndpoint").is_none());
        assert!(execution.get("directV2Router").is_none());
    }
    data
}

// Keep the real API digests and deadlines intact. Frontend replay uses
// the recorded time, and cannot request a clock override from the Router.
fn export_frontend(options: &Value, quote: &Value, fees: &Value, ready: &Value, blocked: &Value) {
    let Some(directory) = std::env::var_os("XONE_DIRECT_V2_FIXTURE_DIR") else {
        return;
    };
    let dir = std::path::Path::new(&directory);
    assert!(dir.is_absolute() && dir.is_dir());
    let chain = &options["chains"][0];
    let binding = &quote["executionBinding"];
    let mut fields = json!({"chainKey":chain["chainKey"],"caller":caller(),"recipient":RECIPIENT,
        "sellToken":binding["sellToken"],"buyToken":binding["buyToken"],"kind":quote["kind"],
        "slippageBps":50,"verification":"FAST","constraints":{"maxHops":1}});
    if quote["kind"] == "EXACT_OUT" {
        fields["buyAmount"] = "10000".into();
        fields["maxSellAmount"] = "50000".into();
    } else {
        fields["sellAmount"] = "10000".into();
    }
    assert_eq!(ready["ready"], true);
    assert_eq!(blocked["ready"], false);
    let now = crate::now_ms();
    assert!(now < quote["validity"]["expiresAtMs"].as_u64().unwrap());
    let fixture = json!({"options":options,"fields":fields,"q":quote,
        "fees":fees,"ready":ready,"blocked":blocked,"now":now});
    let id = chain["chainKey"]
        .as_str()
        .unwrap()
        .strip_prefix("evm:")
        .unwrap()
        .parse::<u64>()
        .unwrap();
    let direction = if binding["sellToken"] == chain["pools"][0]["token0"] {
        "forward"
    } else {
        "reverse"
    };
    let name = format!("{id}-{direction}-{}.json", quote["kind"].as_str().unwrap());
    let file = std::fs::File::create_new(dir.join(name)).unwrap();
    serde_json::to_writer(file, &fixture).unwrap();
}

#[tokio::test]
async fn catalog_requires_matching_pool_and_admin() {
    let url = "http://127.0.0.1:1";
    let unconfigured = api(snapshot(), url.into(), false);
    options(&unconfigured, &unconfigured.config.token, false).await;
    let mut configured = api(snapshot(), url.into(), true);
    // Additional configured assets must not leak into this pair's descriptor.
    let cfg = Arc::make_mut(&mut configured.config)
        .config
        .api
        .direct_v2_preparation
        .get_mut("evm:56")
        .unwrap();
    let other = format!("0x{:040x}", 90);
    cfg.token_code_sha256
        .insert(other.clone(), digest(&[0x60, 3]));
    cfg.token_storage_layouts.insert(
        other.clone(),
        xone_config::DirectV2TokenStorageLayout {
            code_sha256: digest(&[0x60, 3]),
            balance_slot: 8,
            allowance_slot: 9,
        },
    );
    cfg.max_allowance_code_sha256
        .insert(other, digest(&[0x60, 3]));
    options(&configured, &configured.config.token, true).await;
    options(&configured, TENANT, false).await;
    let q = quote(&configured, "evm:56", A, B, false).await;
    let (status, body) = prepare_as(
        &configured,
        q["quoteId"].as_str().unwrap(),
        Some(TENANT),
        &fees(),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["error"], "TENANT_POLICY_DENIED");
    // Another pool with the same runtime must not admit this address.
    let settings = Arc::make_mut(&mut configured.config)
        .config
        .api
        .direct_v2_preparation
        .get_mut("evm:56")
        .unwrap();
    settings.pool_code_sha256 =
        [(format!("0x{:040x}", 70), PANCAKE_PAIR_CODE_SHA256.into())].into();
    options(&configured, &configured.config.token, false).await;
}

#[tokio::test]
async fn rejects_unconfigured_unauthorized_invalid_and_expired_requests() {
    let api = api(snapshot(), "http://127.0.0.1:1".into(), false);
    let q = quote(&api, "evm:56", A, B, false).await;
    let id = q["quoteId"].as_str().unwrap();
    assert!(!prepare(&api, id, false, &fees()).await.0.is_success());
    assert_eq!(
        prepare(&api, id, true, &json!({})).await.1["error"],
        "EVM_PREPARATION_REQUEST_INVALID"
    );
    assert_eq!(
        prepare(&api, id, true, &fees()).await.1["error"],
        "EVM_PREPARATION_NOT_CONFIGURED"
    );
    api.cache.lock().unwrap().get_mut(id).unwrap().expires = 0;
    assert_eq!(
        prepare(&api, id, true, &fees()).await.1["error"],
        "QUOTE_EXPIRED"
    );
}

async fn loopback() -> (Api, Arc<Mutex<Node>>, tokio::task::JoinHandle<()>) {
    let s = snapshot();
    let b = &s.reference.block;
    let (factory, pair) = runtimes();
    let node = Arc::new(Mutex::new(Node {
        factory,
        pair,
        allowance: 0,
        swaps: vec![],
        on_swap: None,
        header: json!({
            "hash":b.hash,"parentHash":b.parent_hash,"number":format!("0x{:x}",b.number_or_slot),
            "timestamp":format!("0x{:x}",b.timestamp_ms/1000),"stateRoot":format!("0x{:064x}",7),"baseFeePerGas":"0x1"
        }),
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = api(
        s,
        format!("http://{}", listener.local_addr().unwrap()),
        true,
    );
    let app = Router::new().route("/", post(rpc)).with_state(node.clone());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (api, node, server)
}

#[tokio::test]
async fn discards_ready_wire_if_quote_or_view_changes_during_rpc() {
    let (api, node, server) = loopback().await;
    for replace_view in [false, true] {
        let q = quote(&api, "evm:56", A, B, replace_view).await;
        let id = q["quoteId"].as_str().unwrap().to_owned();
        // Change the cache or replica inside the successful executor eth_call,
        // after the first quote check but before the RPC response reaches the API.
        {
            let mut n = node.lock().unwrap();
            n.allowance = 50_000;
            let shared = api.clone();
            let key = id.clone();
            n.on_swap = Some(Box::new(move || {
                if replace_view {
                    let mut next = snapshot();
                    next.reference.online_generation += 1;
                    next.reference.journal_seq += 1;
                    shared.replica.install_baseline(next).unwrap();
                } else {
                    assert!(shared.cache.lock().unwrap().remove(&key).is_some());
                }
            }));
        }
        let (status, body) = prepare(&api, &id, true, &fees()).await;
        assert!(!status.is_success());
        if replace_view {
            assert_eq!(status, StatusCode::CONFLICT);
            assert_eq!(body["error"], "SNAPSHOT_REORGED");
        } else {
            assert_eq!(body["error"], "UNKNOWN_QUOTE");
        }
        for field in [
            "transaction",
            "unsignedTransaction",
            "component",
            "preparationHash",
        ] {
            assert!(body.get(field).is_none());
        }
        let mut n = node.lock().unwrap();
        assert!(n.on_swap.is_none());
        assert_eq!(n.swaps.len(), 1);
        n.swaps.clear();
    }
    server.abort();
}

#[tokio::test]
async fn prepares_exact_spend_and_blocks_insufficient_approval() {
    let (api, node, server) = loopback().await;
    let catalog = options(&api, &api.config.token, true).await;
    for (sell, buy, exact_out) in [(A, B, false), (A, B, true), (B, A, false), (B, A, true)] {
        let q = quote(&api, "evm:56", sell, buy, exact_out).await;
        let id = q["quoteId"].as_str().unwrap();
        let spend = q["consumedIn"].as_str().unwrap().parse::<u64>().unwrap();
        let receive = q["grossBuyAmount"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        node.lock().unwrap().allowance = spend;
        let (status, mut ready) = prepare(&api, id, true, &fees()).await;
        assert_eq!(status, StatusCode::OK, "{:?}", ready["error"]);
        assert_eq!(ready["ready"], true);
        assert_eq!(ready["requiredInput"], q["consumedIn"]);
        assert_eq!(ready["callerApproval"]["requiredInput"], q["consumedIn"]);
        let mode = if sell == A {
            "PRESERVE_MAX"
        } else {
            "DECREMENT"
        };
        assert_eq!(ready["allowancePolicy"]["mode"], mode);
        assert_eq!(ready["planHash"], q["planHash"]);
        if exact_out {
            assert!(spend < 50_000);
            assert_eq!(ready["inputBudget"], "50000");
            assert_eq!(ready["unusedInputBudget"], (50_000 - spend).to_string());
        }
        for flag in [
            "signed",
            "submitted",
            "independentExecutionVerified",
            "productionReady",
        ] {
            assert_eq!(ready[flag], false);
        }
        let digest = ready
            .as_object_mut()
            .unwrap()
            .remove("preparationHash")
            .unwrap();
        assert_eq!(digest, hash(&ready).unwrap());
        ready["preparationHash"] = digest;
        assert!(ready["unsignedTransaction"].is_string());
        let deadline = (ready["deadlineMs"].as_u64().unwrap() - 1) / 1000;
        let data = format!(
            "0x8fa8cf48{}{}{}{}{spend:064x}{receive:064x}{deadline:064x}",
            address_word(PAIR),
            address_word(sell),
            address_word(buy),
            address_word(RECIPIENT)
        );
        assert_eq!(ready["transaction"]["data"], data);
        {
            let mut n = node.lock().unwrap();
            assert_eq!(n.swaps.len(), 1);
            assert_eq!(n.swaps.pop().unwrap()["data"], data);
            n.allowance = spend - 1;
        }
        let (status, blocked) = prepare(&api, id, true, &fees()).await;
        assert_eq!(status, StatusCode::OK, "{:?}", blocked["error"]);
        assert_eq!(blocked["ready"], false);
        assert_eq!(blocked["blockers"], json!(["EVM_APPROVAL_REQUIRED"]));
        export_frontend(&catalog, &q, &fees(), &ready, &blocked);
        assert!(blocked["transaction"].is_null() && blocked["unsignedTransaction"].is_null());
        assert!(node.lock().unwrap().swaps.is_empty());
    }
    server.abort();
}
