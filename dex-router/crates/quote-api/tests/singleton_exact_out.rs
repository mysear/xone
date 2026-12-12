use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tower::ServiceExt;
use xone_domain::{
    hash, scope_hash, Amount, BlockRef, Pool, Snapshot, SnapshotRef, SCHEMA_VERSION,
};
use xone_quote_api::Api;
const MAX: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639935";

fn assert_amount_bound(quote: &Value, pool: &Pool, zero_for_one: bool, exact_in: bool) {
    let bound = &quote["quality"]["objectiveBound"];
    assert_eq!(
        bound["scope"],
        "RETAINED_SUPPORTED_PATHS_INCLUDING_SINGLETON_CL_AT_SNAPSHOT"
    );
    assert_eq!(bound["candidatePaths"], 1);
    let state = pool
        .singleton_cl
        .as_ref()
        .unwrap_or_else(|| &pool.singleton_advanced.as_ref().unwrap().snapshot);
    let price = &state.core.sqrt_price_x96.0;
    let price_squared = price * price;
    let one: Amount = "1".parse().unwrap();
    let scale = one.0 << 192usize;
    let (output_rate, input_rate) = if zero_for_one {
        (price_squared, scale)
    } else {
        (scale, price_squared)
    };
    // A hook may override the LP fee. Otherwise apply the directional
    // protocol charge and the LP charge on the remaining input.
    let fee = if pool
        .singleton_advanced
        .as_ref()
        .is_some_and(|advanced| !advanced.hook_model.is_empty())
    {
        0
    } else {
        let protocol = u64::from(if zero_for_one {
            state.protocol_fee0
        } else {
            state.protocol_fee1
        });
        let lp = u64::from(state.lp_fee);
        protocol + lp - protocol * lp / 1_000_000
    };
    let output_rate = output_rate * (1_000_000u64 - fee);
    let input_rate = input_rate * 1_000_000u64;
    let output: Amount = serde_json::from_value(quote["grossBuyAmount"].clone()).unwrap();
    if exact_in {
        assert_eq!(bound["objective"], "GROSS_OUTPUT_UPPER_BOUND");
        let input: Amount = serde_json::from_value(quote["consumedIn"].clone()).unwrap();
        let upper = (&input.0 * output_rate) / input_rate;
        assert!(upper >= output.0);
        assert_eq!(bound["limitAtoms"], upper.to_string());
        assert_eq!(bound["gapAtoms"], (upper - &output.0).to_string());
        return;
    }
    assert_eq!(bound["objective"], "REQUIRED_INPUT_LOWER_BOUND");
    let input: Amount = serde_json::from_value(quote["requiredSellAmount"].clone()).unwrap();
    let lower = (&output.0 * input_rate + (&output_rate - 1u8)) / output_rate;
    assert!(lower <= input.0);
    assert_eq!(bound["limitAtoms"], lower.to_string());
    assert_eq!(bound["gapAtoms"], (&input.0 - lower).to_string());
}

fn corpus() -> Value {
    serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/singleton-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn setup() -> (Api, Snapshot) {
    configure(|_| {})
}
fn configure(customize: impl FnOnce(&mut xone_config::ConfigSnapshot)) -> (Api, Snapshot) {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "singleton-original-output-regression".into();
    c.config.routing.max_state_age_ms = 315360000000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 2;
    c.config.routing.split_parts = 4;
    c.config.routing.max_candidates = 16;
    c.config.routing.max_expansions = 10000;
    c.config.api.requests_per_minute = 10000;
    c.config.api.quote_timeout_ms = 30000;
    customize(&mut c);
    let chain = c
        .config
        .chains
        .iter()
        .find(|chain| chain.key == "evm:31337")
        .unwrap();
    let snapshot = Snapshot {
        reference: SnapshotRef {
            block: BlockRef {
                chain_key: chain.key.clone(),
                number_or_slot: 100,
                hash: format!("0x{}", "ab".repeat(32)),
                parent_hash: format!("0x{}", "cd".repeat(32)),
                timestamp_ms: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as u64,
            },
            canonical_epoch: 1,
            journal_seq: 1,
            schema_version: SCHEMA_VERSION,
            adapter_set_hash: String::new(),
            online_generation: 1,
            scope_hash: String::new(),
            writer_epoch: 1,
            owner_service: chain.owner_service.clone(),
            owner_assignment_version: chain.assignment_version,
        },
        pools: Vec::new(),
        source: "CONTROLLED_SINGLETON_OUTPUT_CORE".into(),
        history_gaps: Vec::new(),
        history_gap_archive: None,
    };
    let api = Api::new(c).unwrap();
    (api, snapshot)
}
fn install(api: &Api, s: &mut Snapshot, pools: Vec<Pool>) {
    s.reference.online_generation += 1;
    s.reference.journal_seq += 1;
    s.reference.scope_hash = scope_hash(&pools).unwrap();
    s.reference.adapter_set_hash = hash(
        &pools
            .iter()
            .map(|p| p.adapter_version.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
    )
    .unwrap();
    s.pools = pools;
    s.source = "CONTROLLED_SINGLETON_OUTPUT_CORE".into();
    api.replica.install_baseline(s.clone()).unwrap();
}
async fn call(api: &Api, url: &str, body: Value) -> (StatusCode, Value) {
    let r = api
        .handler()
        .oneshot(
            Request::builder()
                .method(
                    if url.starts_with("/internal/") || url.ends_with("quote-options") {
                        "GET"
                    } else {
                        "POST"
                    },
                )
                .uri(url)
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        r.status(),
        serde_json::from_slice(&to_bytes(r.into_body(), 8 << 20).await.unwrap()).unwrap(),
    )
}
fn tokens(p: &Pool, i: usize, j: usize) -> Vec<String> {
    if let Some(s) = &p.multi_asset {
        vec![s.assets[i].token.clone(), s.assets[j].token.clone()]
    } else {
        let t = [&p.token0, &p.token1];
        vec![t[i].clone(), t[j].clone()]
    }
}
fn request(pair: &[String], target: &Value, budget: Value) -> Value {
    json!({"chainKey":"evm:31337","kind":"EXACT_OUT","sellToken":pair[0],"buyToken":pair[1],"buyAmount":target,"maxSellAmount":budget,"caller":"0x000000000000000000000000000000000000dead","recipient":"0x000000000000000000000000000000000000beef","slippageBps":0,"verification":"FAST"})
}
fn record(index: usize, value: Value) {
    if let Ok(dir) = std::env::var("XONE_SINGLETON_API_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            std::path::Path::new(&dir).join(format!("case-{index}.json")),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }
}
#[tokio::test]
async fn singleton_http_full_targets_plans_views_and_limits_match_original_core() {
    let f = corpus();
    let (api, mut snapshot) = setup();
    let mut seen = BTreeSet::new();
    let (mut success, mut rejected) = (0, 0);
    for (index, c) in f["cases"].as_array().unwrap().iter().enumerate() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        install(&api, &mut snapshot, vec![p.clone()]);
        let i = usize::from(!c["zeroForOne"].as_bool().unwrap());
        let pair = tokens(&p, i, 1 - i);
        let req = request(&pair, &c["target"], json!(MAX));
        let (status, q) = call(&api, "/v1/quote-exact-out", req.clone()).await;
        if c["passed"] == false {
            assert_eq!(status, StatusCode::NOT_FOUND, "{q}");
            assert_eq!(q["error"], "NO_ROUTE");
            record(
                index,
                json!({"index":index,"passed":false,"request":req,"response":q,"status":status.as_u16()}),
            );
            rejected += 1;
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{}: {q}", p.protocol);
        assert_eq!(q["requiredSellAmount"], c["requiredInput"]);
        assert_eq!(q["grossBuyAmount"], c["target"]);
        assert_eq!(q["outputSurplus"], "0");
        assert_amount_bound(&q, &p, i == 0, false);
        let id = q["quoteId"].as_str().unwrap();
        let (_, e) = call(
            &api,
            &format!("/internal/quotes/{id}/evidence"),
            Value::Null,
        )
        .await;
        let plan: xone_execution_plan::exact_out::ExactOutPlan =
            serde_json::from_value(e["execution_plan"].clone()).unwrap();
        xone_execution_plan::exact_out::verify(&plan).unwrap();
        let mut broken = plan.clone();
        broken.allocation.routes[0].edges[0].from_token = Some(pair[0].clone());
        assert!(xone_execution_plan::exact_out::build(
            &broken.context,
            &broken.allocation,
            &broken.snapshot,
            &broken.economic_policy_hash
        )
        .is_err());
        let mut other_manager = plan.clone();
        other_manager.allocation.routes[0].factory =
            "0x000000000000000000000000000000000000dead".into();
        assert!(xone_execution_plan::exact_out::build(
            &other_manager.context,
            &other_manager.allocation,
            &other_manager.snapshot,
            &other_manager.economic_policy_hash
        )
        .is_err());
        if seen.insert(p.protocol.clone()) {
            let (_, options) = call(&api, "/v1/quote-options", Value::Null).await;
            let chain = options["chains"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["chainKey"] == "evm:31337")
                .unwrap();
            let view = &chain["protocolViews"][0];
            assert!(view["capabilities"]["quoteModes"]
                .as_array()
                .unwrap()
                .contains(&json!("EXACT_OUT")));
            assert_eq!(view["capabilities"]["executionPreparation"], false);
            assert_eq!(
                q["protocolViewIds"][format!("{}@{}", p.protocol, p.adapter_version)],
                view["viewId"]
            );
            assert_ne!(
                call(&api, &format!("/v1/quotes/{id}/build"), json!({}))
                    .await
                    .0,
                StatusCode::OK
            );
        }
        success += 1;
        let mut low = req.clone();
        let n: xone_domain::Amount = c["requiredInput"].as_str().unwrap().parse().unwrap();
        low["maxSellAmount"] = (n.0 - 1u8).to_string().into();
        let (low_status, low_response) = call(&api, "/v1/quote-exact-out", low.clone()).await;
        assert_eq!(low_status, StatusCode::BAD_REQUEST);
        assert_eq!(low_response["error"], "EXACT_OUT_MAX_INPUT");
        record(
            index,
            json!({"index":index,"passed":true,"request":req,"response":q,"evidence":e,"status":status.as_u16(),"budgetControl":{"request":low,"status":low_status.as_u16(),"response":low_response}}),
        );
    }
    assert_eq!((success, rejected), (424, 220));
    assert_eq!(seen.len(), 2);
}

#[tokio::test]
async fn singleton_http_advanced_native_output_in_both_directions() {
    use xone_domain::singleton::{SingletonAdvancedState, DYNAMIC_FEE_FLAG, ZERO_ADDRESS};

    let (api, mut snapshot) = setup();
    let fixture = corpus();
    for protocol in ["uniswap-v4", "pancake-infinity-cl"] {
        for zero in [true, false] {
            let case = fixture["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| {
                    case["pool"]["protocol"] == protocol
                        && case["passed"] == true
                        && case["zeroForOne"] == zero
                })
                .unwrap();
            let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
            let mut core = pool.singleton_cl.take().unwrap();
            core.hooks = "0x0000000000000000000000000000000000010000".into();
            let mut advanced = SingletonAdvancedState {
                protocol: protocol.into(),
                currency0: ZERO_ADDRESS.into(),
                currency1: pool.token1.clone(),
                key_fee: DYNAMIC_FEE_FLAG,
                snapshot_block_hash: snapshot.reference.block.hash.clone(),
                hook_model: String::new(),
                snapshot: core,
            };
            advanced.snapshot.pool_id = advanced.key_id().unwrap();
            pool.token0 = advanced.currency0.clone();
            pool.pool_id = format!(
                "{}/{}",
                advanced.snapshot.manager, advanced.snapshot.pool_id
            );
            pool.protocol.push_str("-advanced");
            pool.adapter_version = xone_domain::protocols::protocol(&pool.protocol)
                .unwrap()
                .adapter
                .into();
            pool.singleton_advanced = Some(advanced);
            install(&api, &mut snapshot, vec![pool.clone()]);
            let index = usize::from(!zero);
            let request = request(
                &tokens(&pool, index, 1 - index),
                &case["target"],
                json!(MAX),
            );
            let (status, quote) = call(&api, "/v1/quote-exact-out", request).await;
            assert_eq!(status, StatusCode::OK, "{protocol} {zero}: {quote}");
            assert_eq!(quote["requiredSellAmount"], case["requiredInput"]);
            assert_eq!(quote["grossBuyAmount"], case["target"]);
            assert_amount_bound(&quote, &pool, zero, false);
        }
    }
}
#[tokio::test]
#[ignore = "requires the original Cancun PoolManager quote results"]
async fn v4_settlement_hook_http_matches_original_pool_manager() {
    let path = std::env::var_os("XONE_V4_HOOK_QUOTES").unwrap();
    let fixture: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 8);
    let genesis_hash = format!("0x{}", "bc".repeat(32));
    let header = std::sync::Arc::new(std::sync::Mutex::new(Value::Null));
    let corrupt = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let rpc = {
        let fixture = std::sync::Arc::new(fixture.clone());
        let (genesis_hash, header, corrupt) =
            (genesis_hash.clone(), header.clone(), corrupt.clone());
        axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
                let (fixture, genesis_hash, header, corrupt) = (
                    fixture.clone(),
                    genesis_hash.clone(),
                    header.clone(),
                    corrupt.clone(),
                );
                async move {
                    let block = header.lock().unwrap().clone();
                    let result = match request["method"].as_str().unwrap() {
                        "eth_chainId" => json!("0x7a69"),
                        "eth_getBlockByNumber" if request["params"][0] == "0x0" => {
                            json!({"hash": genesis_hash})
                        }
                        "eth_getBlockByNumber" => block.clone(),
                        "eth_getCode" => {
                            assert_eq!(request["params"][1]["blockHash"], block["hash"]);
                            assert_eq!(request["params"][1]["requireCanonical"], true);
                            if request["params"][0] == fixture["executor"] {
                                if corrupt.load(std::sync::atomic::Ordering::Relaxed) {
                                    json!("0x00")
                                } else {
                                    fixture["executorCode"].clone()
                                }
                            } else if request["params"][0] == fixture["cases"][0]["manager"] {
                                fixture["managerCode"].clone()
                            } else {
                                fixture["tokenCode"].clone()
                            }
                        }
                        method => panic!("unexpected V4 build RPC method {method}"),
                    };
                    axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                }
            }),
        )
    };
    let server = tokio::spawn(async move { axum::serve(listener, rpc).await.unwrap() });
    let (api, mut snapshot) = configure(|config| {
        let chain = config
            .config
            .chains
            .iter_mut()
            .find(|c| c.key == "evm:31337")
            .unwrap();
        chain.rpc_urls = vec![url];
        chain.genesis_hash = genesis_hash;
        let token_digests: std::collections::BTreeMap<_, _> = cases
            .iter()
            .flat_map(|case| [&case["currency0"], &case["currency1"]])
            .filter_map(Value::as_str)
            .filter(|token| *token != xone_domain::singleton::ZERO_ADDRESS)
            .map(|token| (token, &fixture["tokenCodeSha256"]))
            .collect();
        config.config.api.v4_execution.insert(chain.key.clone(), serde_json::from_value(json!({
            "executor": fixture["executor"], "executor_code_sha256": fixture["executorCodeSha256"],
            "token_code_sha256": token_digests,
        })).unwrap());
    });
    snapshot.reference.block.timestamp_ms -= snapshot.reference.block.timestamp_ms % 1000;
    *header.lock().unwrap() = json!({
        "number": "0x64", "hash": snapshot.reference.block.hash, "parentHash": snapshot.reference.block.parent_hash,
        "timestamp": format!("0x{:x}", snapshot.reference.block.timestamp_ms / 1000),
        "stateRoot": format!("0x{}", "1".repeat(64)), "baseFeePerGas": "0x0",
    });
    for case in cases {
        let zero = case["zeroForOne"].as_bool().unwrap();
        let exact_in = case["exactIn"].as_bool().unwrap();
        let pool = settlement_hook_pool(
            case,
            "uniswap-v4",
            xone_domain::singleton::V4_SETTLEMENT_HOOK_MODEL,
            "",
            &snapshot.reference.block.hash,
        );
        let i = usize::from(!zero);
        let pair = tokens(&pool, i, 1 - i);
        let input: xone_domain::Amount = case["input"].as_str().unwrap().parse().unwrap();
        let output = case["output"].as_str().unwrap().parse().unwrap();
        let next = if exact_in {
            let quote = xone_protocol_math::quote_exact_in(&pool, &input, zero).unwrap();
            assert_eq!(quote.amount_out, output);
            quote.next_pool
        } else {
            let quote =
                xone_protocol_math::exact_out::quote_exact_out(&pool, &output, zero).unwrap();
            assert_eq!(quote.amount_in, input);
            quote.next_pool
        };
        let core = &next.singleton_advanced.as_ref().unwrap().snapshot.core;
        assert_eq!(core.sqrt_price_x96.to_string(), case["priceAfter"]);
        assert_eq!(i64::from(core.tick), case["tickAfter"]);
        install(&api, &mut snapshot, vec![pool]);
        let input_limit = if exact_in {
            input.clone()
        } else {
            xone_domain::Amount::checked(&input.0 + 1000u32).unwrap()
        };
        let (status, quote) = if exact_in {
            call(&api, "/v1/quote", json!({
                "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":pair[0],"buyToken":pair[1],
                "sellAmount":case["input"],"caller":"0x000000000000000000000000000000000000dead",
                "recipient":"0x000000000000000000000000000000000000beef","slippageBps":0,
                "verification":"FAST"
            })).await
        } else {
            let mut body = request(&pair, &case["output"], json!(input_limit));
            body["slippageBps"] = 100.into();
            call(&api, "/v1/quote-exact-out", body).await
        };
        assert_eq!(status, StatusCode::OK, "{case}: {quote}");
        assert_eq!(quote["grossBuyAmount"], case["output"]);
        assert_amount_bound(&quote, &snapshot.pools[0], zero, exact_in);
        let sell_field = if exact_in {
            "consumedIn"
        } else {
            "requiredSellAmount"
        };
        assert_eq!(quote[sell_field], case["input"]);
        let build_url = format!("/v1/quotes/{}/build", quote["quoteId"].as_str().unwrap());
        let (status, built) = call(&api, &build_url, json!({})).await;
        assert_eq!(status, StatusCode::OK, "{case}: {built}");
        assert_eq!(built["transaction"]["to"], fixture["executor"]);
        assert_eq!(built["binding"]["input_limit"], json!(input_limit));
        let value = if pair[0] == xone_domain::singleton::ZERO_ADDRESS {
            assert!(built["callerApproval"].is_null());
            json!(input_limit)
        } else {
            assert!(built["callerApproval"].is_object());
            json!("0")
        };
        assert_eq!(built["transaction"]["value"], value);
        let calldata = built["transaction"]["data"].as_str().unwrap();
        assert!(calldata.starts_with("0x31d2461f"));
        assert_eq!(calldata.len(), 10 + 11 * 64);
        assert_eq!(
            &calldata[10 + 7 * 64..10 + 8 * 64],
            hex::encode(input_limit.to_be_bytes().unwrap())
        );
        corrupt.store(true, std::sync::atomic::Ordering::Relaxed);
        let (status, _) = call(&api, &build_url, json!({})).await;
        assert_ne!(status, StatusCode::OK);
        corrupt.store(false, std::sync::atomic::Ordering::Relaxed);
    }
    server.abort();
}

fn settlement_hook_pool(
    case: &Value,
    protocol: &str,
    model: &str,
    parameters: &str,
    block_hash: &str,
) -> Pool {
    use xone_domain::singleton::SingletonAdvancedState;
    let mut state: SingletonAdvancedState = serde_json::from_value(json!({
        "protocol": protocol,
        "currency0": case["currency0"],
        "currency1": case["currency1"],
        "key_fee": 0x800000,
        "snapshot_block_hash": block_hash,
        "hook_model": model,
        "snapshot": {
            "manager": case["manager"],
            "manager_code_sha256": case["managerCodeSha256"],
            "pool_id": "",
            "lp_fee": 0,
            "protocol_fee0": 0,
            "protocol_fee1": 0,
            "hooks": case["hook"],
            "parameters": parameters,
            "core": {
                "sqrt_price_x96": "79228162514264337593543950336",
                "tick": 0, "liquidity": "1000000000000", "tick_spacing": 60, "max_steps": 8,
                "tick_words": [{"word_pos": -1, "bitmap": "28948022309329048855892746252171976963317496166410141009864396001978282409984"}, {"word_pos": 0, "bitmap": "4"}],
                "ticks": [{"tick": -120, "liquidity_gross": "1000000000000", "liquidity_net": "1000000000000"}, {"tick": 120, "liquidity_gross": "1000000000000", "liquidity_net": "-1000000000000"}],
            },
        },
    })).unwrap();
    state.snapshot.pool_id = state.key_id().unwrap();
    assert_eq!(
        SingletonAdvancedState::from_proto(state.to_proto().unwrap()).unwrap(),
        state
    );
    let protocol = format!("{protocol}-advanced");
    serde_json::from_value(json!({
        "chain_key": "evm:31337",
        "pool_id": format!("{}/{}", state.snapshot.manager, state.snapshot.pool_id),
        "protocol": protocol,
        "token0": state.currency0,
        "token1": state.currency1,
        "reserve0": "0", "reserve1": "0", "fee_numerator": 0, "fee_denominator": 1_000_000,
        "adapter_version": xone_domain::protocols::protocol(&protocol).unwrap().adapter,
        "token_behavior": "standard",
        "singleton_advanced": state,
    }))
    .unwrap()
}

fn infinity_runtime_digest(case: &Value, address: &str) -> String {
    use sha2::{Digest, Sha256};
    let raw = case["executionCode"][address].as_str().unwrap();
    hex::encode(Sha256::digest(hex::decode(&raw[2..]).unwrap()))
}

async fn infinity_build_api(
    cases: &[&Value],
) -> (
    Api,
    Snapshot,
    tokio::task::JoinHandle<()>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    use std::collections::BTreeMap;
    use std::sync::{atomic::AtomicBool, Arc, Mutex};

    let genesis = format!("0x{}", "56".repeat(32));
    let header = Arc::new(Mutex::new(Value::Null));
    let corrupt = Arc::new(AtomicBool::new(false));
    let mut code = BTreeMap::new();
    let mut manager_vaults = BTreeMap::new();
    let mut executors = BTreeSet::new();
    for case in cases {
        let executor = case["executor"].as_str().unwrap().to_owned();
        executors.insert(executor.clone());
        code.insert(executor, case["executorRuntime"].clone());
        code.extend(case["executionCode"].as_object().unwrap().clone());
        manager_vaults.insert(
            case["manager"].as_str().unwrap().to_owned(),
            case["vault"].as_str().unwrap().to_owned(),
        );
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let handler = {
        let data = Arc::new((
            code,
            manager_vaults,
            executors,
            header.clone(),
            genesis.clone(),
            corrupt.clone(),
        ));
        axum::Router::new().route(
            "/",
            axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
                let data = data.clone();
                async move {
                    let (code, manager_vaults, executors, header, genesis, corrupt) = data.as_ref();
                    let block = header.lock().unwrap().clone();
                    let params = &request["params"];
                    let result = match request["method"].as_str().unwrap() {
                        "eth_chainId" => json!("0x7a69"),
                        "eth_getBlockByNumber" if params[0] == "0x0" => json!({"hash": genesis}),
                        "eth_getBlockByNumber" => block.clone(),
                        "eth_getCode" | "eth_call" => {
                            assert_eq!(params[1]["blockHash"], block["hash"]);
                            assert_eq!(params[1]["requireCanonical"], true);
                            if request["method"] == "eth_getCode" {
                                let address = params[0].as_str().unwrap();
                                if executors.contains(address)
                                    && corrupt.load(std::sync::atomic::Ordering::Relaxed)
                                {
                                    json!("0x00")
                                } else {
                                    code[address].clone()
                                }
                            } else {
                                let to = params[0]["to"].as_str().unwrap();
                                let calldata = params[0]["data"].as_str().unwrap();
                                if calldata == "0xfbfa77cf" {
                                    json!(format!("0x{:0>64}", &manager_vaults[to][2..]))
                                } else {
                                    let manager = format!("0x{}", &calldata[34..]);
                                    assert!(calldata.starts_with("0x8403be91"));
                                    assert_eq!(manager_vaults[&manager], to);
                                    json!(format!("0x{:064x}", 1))
                                }
                            }
                        }
                        method => panic!("unexpected Infinity build RPC method {method}"),
                    };
                    axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
                }
            }),
        )
    };
    let server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let (api, mut snapshot) = configure(|config| {
        let chain = config
            .config
            .chains
            .iter_mut()
            .find(|c| c.key == "evm:31337")
            .unwrap();
        chain.rpc_urls = vec![url];
        chain.genesis_hash = genesis;
        let mut managers = BTreeMap::new();
        for case in cases {
            let manager = case["manager"].as_str().unwrap();
            let token_digests: BTreeMap<_, _> = cases
                .iter()
                .filter(|c| c["manager"] == manager)
                .flat_map(|c| [(c, &c["currency0"]), (c, &c["currency1"])])
                .map(|(c, value)| (c, value.as_str().unwrap()))
                .filter(|(_, token)| *token != xone_domain::singleton::ZERO_ADDRESS)
                .map(|(c, token)| (token, infinity_runtime_digest(c, token)))
                .collect();
            managers.insert(manager.to_owned(), serde_json::from_value(json!({
                "vault":case["vault"], "vault_code_sha256":case["vaultCodeSha256"],
                "transaction": {"executor":case["executor"], "executor_code_sha256":case["executorCodeSha256"], "token_code_sha256":token_digests},
            })).unwrap());
        }
        config
            .config
            .api
            .infinity_execution
            .insert(chain.key.clone(), managers);
    });
    snapshot.reference.block.timestamp_ms -= snapshot.reference.block.timestamp_ms % 1000;
    *header.lock().unwrap() = json!({
        "number": "0x64", "hash": snapshot.reference.block.hash, "parentHash": snapshot.reference.block.parent_hash,
        "timestamp": format!("0x{:x}", snapshot.reference.block.timestamp_ms / 1000),
        "stateRoot": format!("0x{}", "1".repeat(64)), "baseFeePerGas": "0x0",
    });
    (api, snapshot, server, corrupt)
}

async fn assert_infinity_build(
    api: &Api,
    case: &Value,
    quote: &Value,
    input_limit: &Value,
    sell_token: &str,
    corrupt: &std::sync::atomic::AtomicBool,
) {
    use std::sync::atomic::Ordering;
    let url = format!("/v1/quotes/{}/build", quote["quoteId"].as_str().unwrap());
    let (status, built) = call(api, &url, json!({})).await;
    assert_eq!(status, StatusCode::OK, "{built}");
    assert_eq!(built["transaction"]["to"], case["executor"]);
    assert_eq!(built["binding"]["infinity"]["vault"], case["vault"]);
    assert_eq!(built["binding"]["infinity"]["is_bin"], case["bin"]);
    assert_eq!(built["binding"]["input_limit"], *input_limit);
    assert_eq!(built["binding"]["output_limit"], case["output"]);
    let data = built["transaction"]["data"].as_str().unwrap();
    assert_eq!(data.len(), 10 + 12 * 64);
    assert!(data.starts_with("0xaa5397ac"));
    assert_eq!(
        &data[10 + 3 * 64 + 24..10 + 4 * 64],
        &case["manager"].as_str().unwrap()[2..]
    );
    if sell_token == xone_domain::singleton::ZERO_ADDRESS {
        assert_eq!(built["transaction"]["value"], *input_limit);
        assert!(built["callerApproval"].is_null());
    } else {
        assert_eq!(built["transaction"]["value"], "0");
        assert!(built["callerApproval"].is_object());
    }
    corrupt.store(true, Ordering::Relaxed);
    let (status, _) = call(api, &url, json!({})).await;
    assert_ne!(status, StatusCode::OK);
    corrupt.store(false, Ordering::Relaxed);
}

#[tokio::test]
#[ignore = "requires the original Cancun Infinity Manager/Vault replay"]
async fn infinity_cl_settlement_hook_http_matches_original_manager() {
    use xone_domain::singleton::INFINITY_SETTLEMENT_HOOK_MODEL;
    let path = std::env::var_os("XONE_INFINITY_HOOK_QUOTES").unwrap();
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases: Vec<_> = cases.iter().filter(|case| case["bin"] == false).collect();
    let (api, mut snapshot, server, corrupt) = infinity_build_api(&cases).await;
    let mut checked = 0;
    for case in cases {
        let parameters = format!("0x{:064x}", (60u32 << 16) | 0xcc0);
        let pool = settlement_hook_pool(
            case,
            "pancake-infinity-cl",
            INFINITY_SETTLEMENT_HOOK_MODEL,
            &parameters,
            &snapshot.reference.block.hash,
        );
        let zero = case["zeroForOne"].as_bool().unwrap();
        let exact_in = case["exactIn"].as_bool().unwrap();
        let i = usize::from(!zero);
        let pair = tokens(&pool, i, 1 - i);
        let input: xone_domain::Amount = case["input"].as_str().unwrap().parse().unwrap();
        let output = case["output"].as_str().unwrap().parse().unwrap();
        let next = if exact_in {
            let swap = xone_protocol_math::quote_exact_in(&pool, &input, zero).unwrap();
            assert_eq!(swap.amount_out, output);
            swap.next_pool
        } else {
            let swap =
                xone_protocol_math::exact_out::quote_exact_out(&pool, &output, zero).unwrap();
            assert_eq!(swap.amount_in, input);
            swap.next_pool
        };
        let core = &next.singleton_advanced.as_ref().unwrap().snapshot.core;
        assert_eq!(core.sqrt_price_x96.to_string(), case["stateAfter"]);
        assert_eq!(i64::from(core.tick), case["tickAfter"]);
        install(&api, &mut snapshot, vec![pool]);
        let input_limit = if exact_in {
            json!(input)
        } else {
            json!((&input.0 + 100u32).to_string())
        };
        let (status, quote) = if exact_in {
            call(&api, "/v1/quote", json!({
                "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":pair[0],"buyToken":pair[1],
                "sellAmount":case["input"],"caller":"0x000000000000000000000000000000000000dead",
                "recipient":"0x000000000000000000000000000000000000beef","slippageBps":0,
                "verification":"FAST"
            })).await
        } else {
            let mut body = request(&pair, &case["output"], input_limit.clone());
            body["slippageBps"] = 100.into();
            call(&api, "/v1/quote-exact-out", body).await
        };
        assert_eq!(status, StatusCode::OK, "{case}: {quote}");
        assert_eq!(quote["grossBuyAmount"], case["output"]);
        assert_amount_bound(&quote, &snapshot.pools[0], zero, exact_in);
        let sell_field = if exact_in {
            "consumedIn"
        } else {
            "requiredSellAmount"
        };
        assert_eq!(quote[sell_field], case["input"]);
        assert_infinity_build(&api, case, &quote, &input_limit, &pair[0], &corrupt).await;
        checked += 1;
    }
    assert_eq!(checked, 8);
    server.abort();
}

#[tokio::test]
#[ignore = "requires the original Cancun Infinity Manager/Vault replay"]
async fn infinity_bin_settlement_hook_http_matches_original_manager() {
    use prost::Message;
    use xone_domain::{
        infinity_bin::InfinityBinState,
        singleton::{INFINITY_SETTLEMENT_HOOK_MODEL, ZERO_ADDRESS},
        wire,
    };
    let path = std::env::var_os("XONE_INFINITY_HOOK_QUOTES").unwrap();
    let cases: Vec<Value> = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let cases: Vec<_> = cases.iter().filter(|case| case["bin"] == true).collect();
    let (api, mut snapshot, server, corrupt) = infinity_build_api(&cases).await;
    let bit255 = ("1".parse::<xone_domain::Amount>().unwrap().0 << 255usize).to_string();
    let root = ("3".parse::<xone_domain::Amount>().unwrap().0 << 127usize).to_string();
    let mut checked = 0;
    for case in cases {
        let parameters = InfinityBinState::key_parameters(25, INFINITY_SETTLEMENT_HOOK_MODEL);
        let token0 = case["currency0"].as_str().unwrap();
        let token1 = case["currency1"].as_str().unwrap();
        let mut state: InfinityBinState = serde_json::from_value(json!({
            "manager": case["manager"], "manager_code_sha256": case["managerCodeSha256"],
            "vault": case["vault"], "vault_code_sha256": case["vaultCodeSha256"],
            "pool_id": "", "hooks": case["hook"], "hook_model": INFINITY_SETTLEMENT_HOOK_MODEL,
            "parameters": parameters, "block_hash": snapshot.reference.block.hash,
            "token0_code_sha256": if token0 == ZERO_ADDRESS { String::new() } else { infinity_runtime_digest(case, token0) },
            "token1_code_sha256": infinity_runtime_digest(case, token1), "bin_step": 25, "active_id": 8388608,
            "lp_fee": 0, "protocol_fee0": 0, "protocol_fee1": 0,
            "max_bins": 8, "max_tree_words": 8, "max_steps": 8,
            "tree_level0": root,
            "tree_level1": [{"index": 127, "value": bit255}, {"index": 128, "value": "1"}],
            "tree_level2": [{"index": 32767, "value": bit255}, {"index": 32768, "value": "3"}],
            "bins": case["binsBefore"],
            "app_reserve0": case["appReserve0Before"], "app_reserve1": case["appReserve1Before"],
            "protocol_fees0": "0", "protocol_fees1": "0", "block_number": snapshot.reference.block.number_or_slot,
            "timestamp": snapshot.reference.block.timestamp_ms / 1000,
        })).unwrap();
        state.pool_id = state
            .key_id(
                case["currency0"].as_str().unwrap(),
                case["currency1"].as_str().unwrap(),
            )
            .unwrap();
        assert_eq!(state.pool_id, case["poolId"]);
        assert_eq!(
            InfinityBinState::from_proto(state.to_proto().unwrap()).unwrap(),
            state
        );
        let pool: Pool = serde_json::from_value(json!({
            "chain_key": "evm:31337",
            "pool_id": format!("{}/{}", state.manager, state.pool_id),
            "protocol": xone_domain::infinity_bin::PROFILE, "adapter_version": xone_domain::infinity_bin::ADAPTER,
            "token0": case["currency0"], "token1": case["currency1"],
            "reserve0": "0", "reserve1": "0", "fee_numerator": 0, "fee_denominator": 1_000_000,
            "token_behavior": "standard", "infinity_bin": state,
        })).unwrap();
        let zero = case["zeroForOne"].as_bool().unwrap();
        let exact_in = case["exactIn"].as_bool().unwrap();
        let i = usize::from(!zero);
        let pair = tokens(&pool, i, 1 - i);
        let input: xone_domain::Amount = case["input"].as_str().unwrap().parse().unwrap();
        let output = case["output"].as_str().unwrap().parse().unwrap();
        let next = if exact_in {
            let swap = xone_protocol_math::quote_exact_in(&pool, &input, zero).unwrap();
            assert_eq!(swap.amount_out, output);
            swap.next_pool
        } else {
            let swap =
                xone_protocol_math::exact_out::quote_exact_out(&pool, &output, zero).unwrap();
            assert_eq!(swap.amount_in, input);
            swap.next_pool
        };
        let next = next.infinity_bin.as_ref().unwrap();
        assert_eq!(next.active_id.to_string(), case["stateAfter"]);
        assert_ne!(next.active_id, 8_388_608);
        assert_eq!(serde_json::to_value(&next.bins).unwrap(), case["binsAfter"]);
        assert_eq!(next.app_reserve0.to_string(), case["appReserve0After"]);
        assert_eq!(next.app_reserve1.to_string(), case["appReserve1After"]);
        assert_eq!(next.lp_fee, 0);
        if let Some(dir) = std::env::var_os("XONE_INFINITY_BIN_WIRE_DIR") {
            if !case["rpcBankAfter"].is_null() {
                let data =
                    std::fs::read(std::path::Path::new(&dir).join(format!("{}.pb", next.pool_id)))
                        .unwrap();
                let wire = wire::InfinityBinState::decode(data.as_slice()).unwrap();
                let observed = InfinityBinState::from_proto(wire).unwrap();
                assert_eq!(observed.pool_id, next.pool_id);
                assert_eq!(observed.hook_model, next.hook_model);
                assert_eq!(observed.hooks, next.hooks);
                assert_eq!(observed.active_id, next.active_id);
                assert_eq!(observed.bins, next.bins);
                assert_eq!(observed.app_reserve0, next.app_reserve0);
                assert_eq!(observed.app_reserve1, next.app_reserve1);
            }
        }
        install(&api, &mut snapshot, vec![pool]);
        let input_limit = if exact_in {
            json!(input)
        } else {
            json!((&input.0 + 100u32).to_string())
        };
        let (status, quote) = if exact_in {
            call(&api, "/v1/quote", json!({
                "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":pair[0],"buyToken":pair[1],
                "sellAmount":case["input"],"caller":"0x000000000000000000000000000000000000dead",
                "recipient":"0x000000000000000000000000000000000000beef","slippageBps":0,
                "verification":"FAST"
            })).await
        } else {
            let mut body = request(&pair, &case["output"], input_limit.clone());
            body["slippageBps"] = 100.into();
            call(&api, "/v1/quote-exact-out", body).await
        };
        assert_eq!(status, StatusCode::OK, "{case}: {quote}");
        assert_eq!(quote["grossBuyAmount"], case["output"]);
        assert_eq!(
            quote[if exact_in {
                "consumedIn"
            } else {
                "requiredSellAmount"
            }],
            case["input"]
        );
        let (objective, limit) = if exact_in {
            ("GROSS_OUTPUT_UPPER_BOUND", &case["input"])
        } else {
            ("REQUIRED_INPUT_LOWER_BOUND", &case["output"])
        };
        assert_eq!(
            quote["quality"]["objectiveBound"],
            json!({
                "scope": "RETAINED_SUPPORTED_PATHS_INCLUDING_INFINITY_BIN_AT_SNAPSHOT",
                "objective": objective,
                "candidatePaths": 1,
                "limitAtoms": limit,
                "gapAtoms": (&input.0 - &output.0).to_string(),
            })
        );
        assert_infinity_build(&api, case, &quote, &input_limit, &pair[0], &corrupt).await;
        checked += 1;
    }
    assert_eq!(checked, 8);
    server.abort();
}

// Replay every original manager proposal, including the capacity failures.
// The refined HTTP allocation can choose integer amounts between grid points.
fn assert_capacity_grid(grid: &Value, pools: &[Pool], quote: &Value) {
    use num_bigint::BigUint;
    use xone_protocol_math::exact_out::quote_exact_out;

    let zero = grid["zeroForOne"].as_bool().unwrap();
    let target: Amount = serde_json::from_value(grid["target"].clone()).unwrap();
    let rows = grid["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    let mut costs = Vec::new();
    for row in rows {
        let mut cost = BigUint::default();
        let mut passed = true;
        let mut assigned = BigUint::default();
        for proposal in row["proposals"].as_array().unwrap() {
            let pool: Pool = serde_json::from_value(proposal["pool"].clone()).unwrap();
            assert!(pools.contains(&pool));
            let amount: Amount = serde_json::from_value(proposal["target"].clone()).unwrap();
            assigned += &amount.0;
            let result = quote_exact_out(&pool, &amount, zero);
            assert_eq!(proposal["passed"], result.is_ok());
            if let Ok(fill) = result {
                assert_eq!(proposal["native"]["input"], fill.amount_in.to_string());
                cost += fill.amount_in.0;
            } else {
                passed = false;
            }
        }
        assert_eq!(assigned, target.0);
        assert_eq!(row["passed"], passed);
        if passed {
            assert_eq!(row["requiredInput"], cost.to_string());
            costs.push(cost);
        }
    }
    let best = costs.into_iter().min().unwrap();
    assert_eq!(grid["bestRequiredInput"], best.to_string());

    let routes: Vec<xone_routing::exact_out::ExactOutPathQuote> =
        serde_json::from_value(quote["routes"].clone()).unwrap();
    let mut used = BTreeSet::new();
    let mut sold = BigUint::default();
    let mut bought = BigUint::default();
    for route in routes {
        assert_eq!(route.edges.len(), 1);
        let edge = &route.edges[0];
        assert_eq!(edge.zero_for_one, zero);
        let pool = pools.iter().find(|p| p.pool_id == edge.pool_id).unwrap();
        assert!(used.insert(&pool.pool_id));
        let fill = quote_exact_out(pool, &route.amount_out, zero).unwrap();
        assert_eq!(fill.amount_in, route.amount_in);
        sold += route.amount_in.0;
        bought += route.amount_out.0;
    }
    assert_eq!(bought, target.0);
    assert_eq!(quote["grossBuyAmount"], grid["target"]);
    assert_eq!(quote["requiredSellAmount"], sold.to_string());
    assert!(sold < best, "expected an improvement over the four-part grid");
    assert_eq!(quote["quality"]["allocationSearch"]["selectedOutsideGrid"], true);
}

#[tokio::test]
async fn singleton_http_capacity_grid_and_old_view_revocation() {
    let f = corpus();
    let (api, mut snapshot) = setup();
    for grid in f["grids"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(grid["pools"].clone()).unwrap();
        install(&api, &mut snapshot, pools.clone());
        let i = usize::from(!grid["zeroForOne"].as_bool().unwrap());
        let pair = tokens(&pools[0], i, 1 - i);
        let req = request(&pair, &grid["target"], json!(MAX));
        let (status, q) = call(&api, "/v1/quote-exact-out", req).await;
        assert_eq!(status, StatusCode::OK, "{q}");
        assert_capacity_grid(grid, &pools, &q);
        let id = q["quoteId"].as_str().unwrap();
        install(&api, &mut snapshot, pools);
        let (_, e) = call(
            &api,
            &format!("/internal/quotes/{id}/evidence"),
            Value::Null,
        )
        .await;
        assert_eq!(e["snapshot_valid"], false);
        let (_, old) = call(&api, &format!("/v1/quotes/{id}/build"), json!({})).await;
        assert_eq!(old["error"], "SNAPSHOT_REORGED");
    }
}
