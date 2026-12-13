//! Controlled OP Stack RPC. Factory and implementation runtimes and the
//! exported Base token runtimes come from chain evidence. State is synthetic.
use super::*;
use xone_routing::exact_out::volatile_deployment;

const ORACLE: &str = "0x420000000000000000000000000000000000000f";
const LOGIC: &str = "0x2ce6311ddae708829bc0784c967b7d77d19fd779";
const POINTER: &str = "0x7050c9e0f4ca769c69bd3a8ef740bc37934f8e2c036e5a723fd8ee048ed3f8c3";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ProxyFault {
    Pointer,
    Padding,
    Code,
    UnpinnedStorage,
    UnpinnedCode,
}

pub(super) fn tokens(chain: &str) -> [&'static str; 2] {
    if chain == "evm:8453" && std::env::var_os("XONE_DIRECT_V2_FIXTURE_DIR").is_some() {
        [WETH, USDC]
    } else {
        [A, B]
    }
}

fn token_runtimes(tokens: [&str; 2]) -> [String; 3] {
    if tokens == [A, B] {
        return ["0x6001".into(), "0x6001".into(), String::new()];
    }
    let path = std::env::var_os("XONE_BASE_PRESTATE").expect("set XONE_BASE_PRESTATE for export");
    let input: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    assert_eq!(input["chain_id"], "8453");
    assert_eq!(
        input["block"]["hash"],
        "0x1dfa68bc932bef7579dc936e2f1f1a4a836016701d1aa47c430fc76ef2617484"
    );
    [WETH, USDC, LOGIC].map(|address| {
        let mut matches = input["deployments"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|row| row["address"] == address);
        let code = matches.next().unwrap()["code"].as_str().unwrap();
        assert!(matches.next().is_none());
        code.to_owned()
    })
}

pub(super) struct Rollup {
    chain_id: u64,
    tokens: [&'static str; 2],
    header: Value,
    factory: &'static str,
    code: std::collections::BTreeMap<&'static str, String>,
    pub(super) allowance: u64,
    pub(super) native: u64,
    pub(super) bad_code: bool,
    pub(super) proxy_fault: Option<ProxyFault>,
    pub(super) low_bound: bool,
    pub(super) changed_fee: bool,
    pub(super) swaps: Vec<Value>,
    pub(super) oracle: Vec<String>,
}

fn selector(signature: &str) -> String {
    format!(
        "0x{}",
        hex::encode(&alloy_primitives::keccak256(signature)[..4])
    )
}

impl Rollup {
    fn call(&mut self, input: &Value) -> Value {
        let to = input["to"].as_str().unwrap();
        let data = input["data"].as_str().unwrap();
        if to == EXECUTOR {
            assert_eq!(input["from"], caller());
            assert!(data.starts_with("0x8fa8cf48"));
            self.swaps.push(input.clone());
            return json!("0x");
        }
        if to == ORACLE {
            assert_eq!(input["from"], caller());
            let fee = if data.starts_with(&selector("getL1Fee(bytes)")) {
                assert_eq!(self.oracle.len() % 3, 0);
                assert_eq!(&data[10..74], format!("{:064x}", 32));
                let len = usize::from_str_radix(&data[74..138], 16).unwrap();
                assert_eq!(data.len(), 138 + len.div_ceil(32) * 64);
                assert!(data[138..].starts_with("02"));
                assert!(data[138 + len * 2..].bytes().all(|c| c == b'0'));
                1001
            } else if data.starts_with(&selector("getL1FeeUpperBound(uint256)")) {
                assert_eq!(self.oracle.len() % 3, 1);
                assert_eq!(&data[10..], &self.oracle.last().unwrap()[74..138]);
                if self.low_bound {
                    999
                } else {
                    2003
                }
            } else {
                assert_eq!(self.oracle.len() % 3, 2);
                assert_eq!(
                    data,
                    format!("{}{:064x}", selector("getOperatorFee(uint256)"), 500000)
                );
                307
            };
            self.oracle.push(data.to_owned());
            return json!(format!("0x{fee:064x}"));
        }
        let [a, b] = self.tokens;
        let token = self.tokens.contains(&to);
        let word = match (to, data) {
            (PAIR, "0xc45a0155") => address_word(self.factory),
            (PAIR, "0x0dfe1681") => address_word(a),
            (PAIR, "0xd21220a7") => address_word(b),
            (PAIR, "0x0902f1ac") => {
                let ts = u64::from_str_radix(&self.header["timestamp"].as_str().unwrap()[2..], 16)
                    .unwrap();
                format!("{:064x}{:064x}{:064x}", 1000000, 2000000, ts - 2)
            }
            (PAIR, _) if data == selector("stable()") => "0".repeat(64),
            _ if token && data == format!("0x70a08231{}", address_word(PAIR)) => {
                format!("{:064x}", if to == a { 1000000 } else { 2000000 })
            }
            _ if token && data == format!("0x70a08231{}", address_word(caller())) => {
                format!("{:064x}", 50000)
            }
            _ if token
                && data
                    == format!(
                        "0xdd62ed3e{}{}",
                        address_word(caller()),
                        address_word(EXECUTOR)
                    ) =>
            {
                format!("{:064x}", self.allowance)
            }
            _ if to == self.factory
                && data
                    == format!(
                        "{}{}{:064x}",
                        selector("getFee(address,bool)"),
                        address_word(PAIR),
                        0
                    ) =>
            {
                format!("{:064x}", if self.changed_fee { 31 } else { 30 })
            }
            _ => panic!("unexpected rollup call to {to}"),
        };
        json!(format!("0x{word}"))
    }
}

async fn rpc(State(state): State<Arc<Mutex<Rollup>>>, Json(req): Json<Value>) -> Json<Value> {
    let mut node = state.lock().unwrap();
    let method = req["method"].as_str().unwrap();
    let params = &req["params"];
    if matches!(
        method,
        "eth_call"
            | "eth_getCode"
            | "eth_getBalance"
            | "eth_getTransactionCount"
            | "eth_getStorageAt"
    ) {
        let anchor = if method == "eth_getStorageAt" {
            assert_eq!(node.tokens, [WETH, USDC]);
            assert_eq!(params[0], USDC);
            assert_eq!(params[1], POINTER);
            &params[2]
        } else {
            &params[1]
        };
        if method != "eth_getTransactionCount" || anchor != "pending" {
            assert_eq!(anchor["requireCanonical"], true);
            let ignore = match node.proxy_fault {
                Some(ProxyFault::UnpinnedStorage) => method == "eth_getStorageAt",
                Some(ProxyFault::UnpinnedCode) => method == "eth_getCode" && params[0] == LOGIC,
                _ => false,
            };
            if anchor["blockHash"] != node.header["hash"] && !ignore {
                return Json(
                    json!({"jsonrpc":"2.0","id":req["id"],"error":{"code":-32000,"message":"unknown block"}}),
                );
            }
        }
    }
    let result = match method {
        "eth_chainId" => json!(format!("0x{:x}", node.chain_id)),
        "eth_getBlockByNumber" if params[0] == "0x0" => {
            json!({"hash":format!("0x{:064x}",node.chain_id),"number":"0x0"})
        }
        "eth_getBlockByNumber" => {
            assert_eq!(params[0], node.header["number"]);
            node.header.clone()
        }
        "eth_getStorageAt" => {
            let word = match node.proxy_fault {
                Some(ProxyFault::Pointer) => address_word(WETH),
                Some(ProxyFault::Padding) => format!("01{}", &address_word(LOGIC)[2..]),
                _ => address_word(LOGIC),
            };
            json!(format!("0x{word}"))
        }
        "eth_getCode" if params[0] == LOGIC && node.proxy_fault == Some(ProxyFault::Code) => {
            json!("0x6008")
        }
        "eth_getCode" if node.bad_code && params[0] == ORACLE => json!("0x6007"),
        "eth_getCode" => json!(node.code[params[0].as_str().unwrap()]),
        "eth_getBalance" => json!(format!("0x{:x}", node.native)),
        "eth_getTransactionCount" => json!("0x1"),
        "eth_call" => node.call(&params[0]),
        _ => panic!("unexpected rollup method {method}"),
    };
    Json(json!({"jsonrpc":"2.0","id":req["id"],"result":result}))
}

fn runtime(id: &str, block: u64, contract: &str, address: &str, expected: &str) -> String {
    let row = deployment_record(id, block, &format!("{contract}-code.json"));
    assert_eq!(row["params"], json!([address, format!("0x{block:x}")]));
    let code = row["response"]["result"].as_str().unwrap();
    assert_eq!(
        digest(&hex::decode(code.strip_prefix("0x").unwrap()).unwrap()),
        expected
    );
    code.to_owned()
}

pub(super) async fn start(chain: &str) -> (Api, Arc<Mutex<Rollup>>, tokio::task::JoinHandle<()>) {
    let (id, height, profile, version, factory_hash, implementation_hash) = match chain {
        "evm:8453" => (
            "base-aerodrome-v2",
            63280446,
            "aerodrome-v2-volatile",
            "aerodrome-v2-volatile/pool-1",
            "103dcf0119df9222aef2686cc14b8377beb9593cd36d0c1f21bc823293044935",
            "20f608a4646c1646912f6051cf6622a6f4cad87bad987324d755f105799788df",
        ),
        "evm:10" => (
            "optimism-velodrome-v2",
            160123776,
            "velodrome-v2-volatile",
            "velodrome-v2-volatile/b3065d8b-1",
            "c8271e0cebe020b6892186a40b8a948058aff8232f2f077a3e6528efaec2d292",
            "da15bb43edf6258b3b5e6a1a2ff807736b79e213901e9b76bb4851d5fa6835b3",
        ),
        _ => panic!("unsupported rollup"),
    };
    let chain_id = chain[4..].parse::<u64>().unwrap();
    let (factory, implementation) = volatile_deployment(chain).unwrap();
    let pair = format!(
        "363d3d373d3d3d363d73{}5af43d82803e903d91602b57fd5bf3",
        &implementation[2..]
    );
    let pair_hash = digest(&hex::decode(&pair).unwrap());
    let [a, b] = tokens(chain);
    let [code_a, code_b, logic] = token_runtimes([a, b]);
    let pins = [(a, &code_a), (b, &code_b)]
        .map(|(address, runtime)| {
            let bytes = hex::decode(runtime.strip_prefix("0x").unwrap()).unwrap();
            (address.to_owned(), digest(&bytes))
        })
        .into();
    let mut code = std::collections::BTreeMap::from([
        (
            factory,
            runtime(id, height, "factory", factory, factory_hash),
        ),
        (
            implementation,
            runtime(
                id,
                height,
                "implementation",
                implementation,
                implementation_hash,
            ),
        ),
        (PAIR, format!("0x{pair}")),
        (a, code_a),
        (b, code_b),
        (EXECUTOR, "0x6002".into()),
        (caller(), "0x".into()),
        (ORACLE, "0x6006".into()),
    ]);
    if b == USDC {
        code.insert(LOGIC, logic);
    }
    let mut s = snapshot();
    let block = &mut s.reference.block;
    block.chain_key = chain.into();
    // Keep the simulated parent and receipt inside the Jovian fee window.
    block.timestamp_ms = 1_770_000_000_000;
    let pool:Pool=serde_json::from_value(json!({
        "chain_key":chain,"protocol":profile,"adapter_version":version,
        "pool_id":PAIR,"token0":a,"token1":b,"token_behavior":"standard",
        "fee_numerator":30,"fee_denominator":10000,"reserve0":"1000000","reserve1":"2000000",
        "stable":{"factory":factory,"factory_code_sha256":factory_hash,
            "implementation":implementation,"implementation_code_sha256":implementation_hash,
            "code_sha256":pair_hash,"rate0":"1000000000000000000","rate1":"1000000000000000000",
            "amplification":"0","max_iterations":255,"admin_fee":0,"raw_balance0":"1000000","raw_balance1":"2000000"}
    })).unwrap();
    s.reference.adapter_set_hash = hash(&[version]).unwrap();
    s.pools = vec![pool];
    s.reference.scope_hash = scope_hash(&s.pools).unwrap();
    let header = json!({"number":format!("0x{:x}",block.number_or_slot),"hash":block.hash,
        "parentHash":block.parent_hash,"timestamp":format!("0x{:x}",block.timestamp_ms/1000),
        "stateRoot":format!("0x{:064x}",7),"baseFeePerGas":"0x1"});
    let node = Arc::new(Mutex::new(Rollup {
        chain_id,
        tokens: [a, b],
        header,
        factory,
        code,
        allowance: 50000,
        native: 1_000_000_000_000_000_000,
        bad_code: false,
        proxy_fault: None,
        low_bound: false,
        changed_fee: false,
        swaps: vec![],
        oracle: vec![],
    }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "controlled-rollup-preparation".into();
    config.config.api.auth_token.clone_from(&config.token);
    config.config.routing.max_state_age_ms = 315360000000;
    config.config.routing.quote_ttl_ms = 30000;
    let c = &mut config.config.chains[0];
    c.key = chain.into();
    c.genesis_hash = format!("0x{chain_id:064x}");
    c.rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    config.config.api.direct_v2_preparation.insert(
        chain.into(),
        xone_config::DirectV2PreparationConfig {
            executor: EXECUTOR.into(),
            executor_code_sha256: digest(&[0x60, 2]),
            token_storage_layouts: layouts(&pins),
            token_code_sha256: pins,
            max_allowance_code_sha256: Default::default(),
            pool_code_sha256: [(PAIR.into(), pair_hash)].into(),
            factory_code_sha256: factory_hash.into(),
            op_oracle_code_sha256: Some(digest(&[0x60, 6])),
        },
    );
    // Includes independent Base runtime digest and mapping checks.
    config.config.api.direct_v2_preparation[chain]
        .validate(chain)
        .unwrap();
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(s).unwrap();
    let app = Router::new().route("/", post(rpc)).with_state(node.clone());
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (api, node, task)
}
