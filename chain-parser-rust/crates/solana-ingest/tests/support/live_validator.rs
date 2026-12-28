use super::{api, orca_support, write_json};
#[path = "raydium_fixture.rs"]
mod raydium_fixture;
use base64::{engine::general_purpose::STANDARD, Engine};
use raydium_fixture::{put_u64, Fixture, CLOCK, PROGRAMDATA};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Write},
    net::{SocketAddr, TcpListener},
    path::{Path, PathBuf},
    process::{Child, Command},
    time::{Duration, Instant},
};
use tokio::{net::TcpStream, sync::mpsc, task::JoinHandle};
use xone_solana_ingest::{
    bank_manifest::{read_bounded, AdmittedCatalog, BankManifest},
    raydium::RpcAccount,
    raydium_clmm::decode_raydium_clmm,
    rpc::{Rpc, TOKEN_PROGRAM},
    service::{Parser, StreamEvidence},
    stream::{account_fingerprint, PROJECTION_SCHEMA_COMMIT},
};

struct TestProcess(Child);

fn measure_mode() -> bool {
    std::env::var("XONE_LIVE_YELLOWSTONE_MEASURE").as_deref() == Ok("1")
}

fn budget_exhausted(status: u16, body: &Value) -> bool {
    status == 504 && body["error"] == "BUDGET_EXHAUSTED"
}

fn percentile(values: &mut [u64], p: usize) -> Option<u64> {
    if values.is_empty() { return None; }
    values.sort_unstable();
    let index = ((p * values.len()).div_ceil(100)).saturating_sub(1);
    values.get(index).copied()
}

#[derive(Default)]
struct MeasureSummary {
    states: BTreeMap<(u16, String), usize>,
    durations: Vec<u64>,
    success_durations: Vec<u64>,
    success: usize,
}

impl MeasureSummary {
    fn observe(&mut self, status: u16, error: Option<&str>, elapsed_ms: u64) {
        *self.states.entry((status, error.unwrap_or("").to_owned())).or_default() += 1;
        self.durations.push(elapsed_ms);
        if status == 200 { self.success += 1; self.success_durations.push(elapsed_ms); }
    }

    fn percentile(&mut self, p: usize) -> Option<u64> {
        if self.durations.is_empty() { return None; }
        percentile(&mut self.durations, p)
    }
}

// A publication can revoke a view during either request. Only the Router's
// two error-only state conflicts may be retried within the original deadline.
fn record_conflict(body: &Value, probe: &str, counts: &mut BTreeMap<String, usize>) {
    let code = body["error"].as_str().unwrap();
    assert!(
        matches!(code, "SNAPSHOT_REORGED" | "QUOTE_STATE_CHANGED"),
        "{body}"
    );
    assert_eq!(*body, json!({"error":code}));
    *counts.entry(format!("{probe}.{code}")).or_default() += 1;
}

pub(super) struct ExpectedRoute<'a> {
    pub sell: &'a str,
    pub buy: &'a str,
    pub pools: &'a [&'a str],
    pub exact_in: &'a str,
    pub target_buy: &'a str,
    pub exact_out: &'a str,
}

impl ExpectedRoute<'_> {
    fn check_path(&self, quote: &Value, pools: &[xone_domain::Pool], exact_out: bool) {
        assert_eq!(quote["sellToken"], self.sell);
        assert_eq!(quote["buyToken"], self.buy);
        let routes = quote["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 1);
        let leg = &routes[0];
        let (path, input, output) = if exact_out {
            assert_eq!(quote["buyAmount"], self.target_buy);
            assert_eq!(quote["maxSellAmount"], "1000");
            assert_eq!(quote["requiredSellAmount"], self.exact_out);
            let amounts = leg["amounts"].as_array().unwrap();
            assert_eq!(amounts.len(), self.pools.len() + 1);
            assert_eq!(amounts[0], self.exact_out);
            assert_eq!(amounts[self.pools.len()], self.target_buy);
            (leg, self.exact_out, self.target_buy)
        } else {
            assert_eq!(quote["sellAmount"], "1000");
            assert_eq!(quote["consumedIn"], "1000");
            (&leg["path"], "1000", self.exact_in)
        };
        assert_eq!(quote["grossBuyAmount"], output);
        assert_eq!(leg["amount_in"], input);
        assert_eq!(leg["amount_out"], output);
        assert_eq!(path["amount_in"], input);
        assert_eq!(path["amount_out"], output);

        // Symmetric pools may quote the same amounts in both directions.
        // Derive every hop from the Parser record bound to this response.
        let edges = path["edges"].as_array().unwrap();
        let tokens = path["tokens"].as_array().unwrap();
        assert_eq!(edges.len(), self.pools.len());
        assert_eq!(tokens.len(), edges.len() + 1);
        assert_eq!(tokens[0], self.sell);
        for (i, (edge, &id)) in edges.iter().zip(self.pools).enumerate() {
            let pool = pools.iter().find(|pool| pool.pool_id == id).unwrap();
            assert_eq!(edge["pool_id"], id);
            assert_eq!(edge["protocol"], pool.protocol);
            let (from, to) = if edge["zero_for_one"].as_bool().unwrap() {
                (&pool.token0, &pool.token1)
            } else {
                (&pool.token1, &pool.token0)
            };
            assert_eq!(tokens[i], from.as_str());
            assert_eq!(tokens[i + 1], to.as_str());
            assert_eq!(edge["to"], to.as_str());
        }
        assert_eq!(tokens[edges.len()], self.buy);
    }
}

// Hold the existing socket open while the validator finalizes blocks, then
// close it so the Parser reconnects to the same Yellowstone retention window.
struct GrpcRelay {
    address: SocketAddr,
    cut: mpsc::Sender<Option<tokio::sync::oneshot::Sender<()>>>,
    task: JoinHandle<()>,
}

impl GrpcRelay {
    async fn start(upstream: SocketAddr) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (cut, mut commands) = mpsc::channel::<Option<tokio::sync::oneshot::Sender<()>>>(1);
        let task = tokio::spawn(async move {
            loop {
                let (mut client, _) = listener.accept().await.unwrap();
                let Ok(mut server) = TcpStream::connect(upstream).await else {
                    continue;
                };
                tokio::select! {
                    result = commands.recv() => {
                        let Some(Some(paused)) = result else { return; };
                        let _ = paused.send(());
                        if commands.recv().await.is_none() { return; }
                    }
                    _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                }
            }
        });
        Self { address, cut, task }
    }

    async fn pause(&self) {
        let (ack, paused) = tokio::sync::oneshot::channel();
        self.cut.send(Some(ack)).await.unwrap();
        paused.await.unwrap();
    }

    async fn disconnect(&self) {
        self.cut.send(None).await.unwrap();
    }
}

impl Drop for GrpcRelay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Drop for TestProcess {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_validator(
    binary: &Path,
    root: &Path,
    rpc_port: u16,
    faucet_port: u16,
    source: Option<&Path>,
) -> TestProcess {
    let name = if source.is_some() {
        "geyser"
    } else {
        "genesis"
    };
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join(format!("{name}.log")))
        .unwrap();
    let mut command = Command::new(binary);
    command
        .arg("--ledger")
        .arg(root.join("ledger"))
        .arg("--account-dir")
        .arg(root.join("accounts"))
        .args(["--bind-address", "127.0.0.1", "--gossip-port", "0", "--rpc-port"])
        .arg(rpc_port.to_string())
        .arg("--faucet-port")
        .arg(faucet_port.to_string())
        .args(["--ticks-per-slot", "64"])
        .env_remove("XONE_BANK_SOURCE_CONFIG")
        .stdout(log.try_clone().unwrap())
        .stderr(log);
    if let Some(source) = source {
        command
            .arg("--geyser-plugin-config")
            .arg(root.join("geyser.json"))
            .env("XONE_BANK_SOURCE_CONFIG", source);
    }
    TestProcess(command.spawn().unwrap())
}

async fn wait_genesis(rpc: &Rpc, url: &str, validator: &mut TestProcess) -> String {
    tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            assert!(
                validator.0.try_wait().unwrap().is_none(),
                "validator exited before RPC startup"
            );
            if let Ok(value) = rpc.call(url, "getGenesisHash", json!([])).await {
                return value.as_str().unwrap().to_owned();
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("validator RPC startup timed out")
}

pub(super) struct Router {
    process: TestProcess,
    url: String,
    client: reqwest::Client,
    scope_floor: Option<Value>,
    strict_head: bool,
    measure_file: Option<File>,
    measure_service: String,
    paired_summary: MeasureSummary,
}

impl Router {
    pub(super) fn start(
        binary: &Path,
        output: &Path,
        parser_url: &str,
        chain: &xone_config::Chain,
    ) -> Self {
        Self::start_with_policy(binary, output, parser_url, chain, false)
    }

    fn start_with_policy(
        binary: &Path,
        output: &Path,
        parser_url: &str,
        chain: &xone_config::Chain,
        strict_head: bool,
    ) -> Self {
        assert!(binary.is_absolute());
        let template = std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER_CONFIG")
            .map(PathBuf::from)
            .expect(
                "set XONE_LIVE_YELLOWSTONE_ROUTER_CONFIG to the absolute Router test config path",
            );
        assert!(
            template.is_absolute(),
            "Router test config path must be absolute"
        );
        let mut config: Value = serde_json::from_slice(&fs::read(template).unwrap()).unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let mut owner = chain.clone();
        owner.rpc_urls.clear();
        owner.pools.clear();
        config["chains"] = json!([owner]);
        if strict_head {
            let age = &mut config["routing"]["max_state_age_ms"];
            assert!(age.as_u64().unwrap() >= live_scope_handoff::MAX_AGE_MS);
            *age = json!(live_scope_handoff::MAX_AGE_MS);
            // Leave room for a zero-slot refusal on the same Bank before
            // the next local publication changes its diagnostic watermark.
            let timeout = &mut config["api"]["quote_timeout_ms"];
            *timeout = json!(timeout.as_u64().unwrap().min(200));
        }
        config["journal"]["source_urls"] = json!([parser_url]);
        config["api"]["listen"] = json!(address.to_string());
        config["api"]["requests_per_minute"] = json!(600);
        config["logging"]["level"] = json!("debug");
        config["state"]["path"] = json!(output.join("router-state"));
        let config_path = output.join("router.json");
        write_json(&config_path, &config);
        let log = File::create(output.join("router.log")).unwrap();
        drop(listener);
        let process = TestProcess(
            Command::new(binary)
                .arg("--config")
                .arg(config_path)
                .stdout(log.try_clone().unwrap())
                .stderr(log)
                .spawn()
                .unwrap(),
        );
        Self {
            process,
            scope_floor: None,
            strict_head,
            measure_file: measure_mode().then(|| OpenOptions::new().create(true).append(true).open(output.join("measure.jsonl")).unwrap()),
            measure_service: if output.file_name().and_then(|v| v.to_str()) == Some("control") { "control".into() } else { "main".into() },
            paired_summary: MeasureSummary::default(),
            url: format!("http://{address}"),
            client: reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(3))
                .build()
                .unwrap(),
        }
    }

    fn record_measurement(&mut self, phase: &str, sent_ms: u64, started: Instant, status: u16, body: &Value) {
        self.record_measurement_elapsed(phase, sent_ms, started.elapsed().as_millis() as u64, status, body);
    }

    pub(super) fn record_measurement_elapsed(&mut self, phase: &str, sent_ms: u64, elapsed_ms: u64, status: u16, body: &Value) {
        let mut row = json!({
            "phase": phase,
            "service": &self.measure_service,
            "sent_ms": sent_ms,
            "http_status": status,
            "error": body.get("error").cloned().unwrap_or(Value::Null),
            "elapsed_ms": elapsed_ms,
            "strict_head": self.strict_head,
        });
        for key in ["snapshotRef", "observedAtMs", "observedHead", "stateAgeMs"] {
            if let Some(value) = body.get(key) { row[key] = value.clone(); }
        }
        let Some(file) = &mut self.measure_file else { return; };
        writeln!(file, "{row}").unwrap();
    }

    fn observe_paired(&mut self, status: u16, body: &Value, elapsed_ms: u64) {
        self.paired_summary.observe(status, body["error"].as_str(), elapsed_ms);
    }

    fn report_paired(&mut self) {
        if self.paired_summary.durations.is_empty() { return; }
        let samples = self.paired_summary.durations.len();
        let states = self.paired_summary.states.clone();
        let success_rate = self.paired_summary.success as f64 / samples as f64;
        let p50 = self.paired_summary.percentile(50).unwrap();
        let p95 = self.paired_summary.percentile(95).unwrap();
        let p99 = self.paired_summary.percentile(99).unwrap();
        let success_p50 = percentile(&mut self.paired_summary.success_durations, 50).unwrap_or(0);
        let success_p95 = percentile(&mut self.paired_summary.success_durations, 95).unwrap_or(0);
        eprintln!(
            "measure paired service={} samples={} states={:?} success_rate={:.3} p50={} p95={} p99={} success_p50={} success_p95={}",
            self.measure_service,
            samples, states, success_rate, p50, p95, p99, success_p50, success_p95,
        );
    }


    async fn check_quotes(
        &mut self,
        parser_url: &str,
        chain: &xone_config::Chain,
        min_seq: Option<u64>,
    ) -> Vec<Value> {
        let pool = &chain.pools[0];
        let pools = [pool.id.as_str()];
        let orca = &chain.pools[1];
        let orca_path = [orca.id.as_str()];
        let forward = [pool.id.as_str(), orca.id.as_str()];
        let reverse = [orca.id.as_str(), pool.id.as_str()];
        let clmm = chain.pools.get(2);
        let clmm_path = clmm.map(|pool| [pool.id.as_str()]);
        let mut expected = vec![
            ExpectedRoute {
                sell: &pool.token0,
                buy: &pool.token1,
                pools: &pools,
                exact_in: "1816",
                target_buy: "100",
                exact_out: "52",
            },
            ExpectedRoute {
                sell: &pool.token1,
                buy: &pool.token0,
                pools: &pools,
                exact_in: "473",
                target_buy: "100",
                exact_out: "204",
            },
            ExpectedRoute {
                sell: &pool.token0,
                buy: &orca.token1,
                pools: &forward,
                exact_in: "1806",
                target_buy: "100",
                exact_out: "53",
            },
            ExpectedRoute {
                sell: &orca.token1,
                buy: &pool.token0,
                pools: &reverse,
                exact_in: "471",
                target_buy: "100",
                exact_out: "206",
            },
        ];
        // Static Whirlpool at price 1, L = 1,000,000, 3,000 ppm, no tick crossed.
        // Both directions yield floor(997 L / (L + 997)) = 996. For output
        // 100 the pool needs ceil(100 L / (L - 100)) = 101 plus one fee unit.
        for (sell, buy) in [(&orca.token0, &orca.token1), (&orca.token1, &orca.token0)] {
            expected.push(ExpectedRoute {
                sell,
                buy,
                pools: &orca_path,
                exact_in: "996",
                target_buy: "100",
                exact_out: "102",
            });
        }
        if let (Some(clmm), Some(path)) = (clmm, clmm_path.as_ref()) {
            expected.extend([
                ExpectedRoute {
                    sell: &clmm.token0,
                    buy: &clmm.token1,
                    pools: path,
                    exact_in: "997",
                    target_buy: "17",
                    exact_out: "18",
                },
                ExpectedRoute {
                    sell: &clmm.token1,
                    buy: &clmm.token0,
                    pools: path,
                    exact_in: "996",
                    target_buy: "17",
                    exact_out: "19",
                },
            ]);
        }
        self.check_routes(parser_url, &chain.key, min_seq, expected)
            .await
    }

    pub(super) async fn quote_options(&mut self, reference: &Value) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                assert!(
                    self.process.0.try_wait().unwrap().is_none(),
                    "Router exited, see router.log"
                );
                if let Ok(response) = self
                    .client
                    .get(format!("{}/v1/quote-options", self.url))
                    .send()
                    .await
                {
                    let options: Value = response.error_for_status().unwrap().json().await.unwrap();
                    let chain = &options["chains"][0];
                    if chain["ready"] == true && chain["snapshotRef"] == *reference {
                        return options;
                    }
                }
                tokio::time::sleep(Duration::from_millis(250)).await;
            }
        })
        .await
        .expect("Router did not publish quote options for the Parser snapshot")
    }

    pub(super) async fn check_routes<'a>(
        &mut self,
        parser_url: &str,
        chain_key: &str,
        min_seq: Option<u64>,
        expected: impl IntoIterator<Item = ExpectedRoute<'a>>,
    ) -> Vec<Value> {
        let mut results = Vec::new();
        for route in expected {
            for (path, mut request) in [
                ("/v1/quote", json!({"kind":"EXACT_IN", "sellAmount":"1000"})),
                (
                    "/v1/quote-exact-out",
                    json!({"kind":"EXACT_OUT", "buyAmount":route.target_buy, "maxSellAmount":"1000"}),
                ),
            ] {
                request["chainKey"] = json!(chain_key);
                request["sellToken"] = json!(route.sell);
                request["buyToken"] = json!(route.buy);
                request["slippageBps"] = json!(50);
                request["verification"] = json!("FAST");
                if self.strict_head {
                    request["statePolicy"] = live_scope_handoff::policy();
                }
                request["constraints"] = json!({"maxHops":route.pools.len()});
                let one_hop = (route.pools.len() == 2).then(|| {
                    let mut restricted = request.clone();
                    restricted["constraints"]["maxHops"] = json!(1);
                    restricted
                });
                let mut outcomes = BTreeMap::new();
                let mut conflicts = BTreeMap::new();
                let mut latest_seq = None;
                let mut timing = Value::Null;
                let mut refusal = None;
                let attempt = tokio::time::timeout(Duration::from_secs(if measure_mode() { 180 } else { 30 }), async {
                    loop {
                        assert!(
                            self.process.0.try_wait().unwrap().is_none(),
                            "Router exited, see router.log"
                        );
                        let sent = xone_observability::now_ms();
                        let started = Instant::now();
                        let result = self
                            .client
                            .post(format!("{}{path}", self.url))
                            .json(&request)
                            .send()
                            .await;
                        if let Ok(response) = result {
                            let status = response.status();
                            let body: Value = response.json().await.unwrap();
                            self.record_measurement("check_routes", sent, started, status.as_u16(), &body);
                            let code = body["error"].as_str().unwrap_or("");
                            *outcomes
                                .entry((status.as_u16(), code.to_owned()))
                                .or_insert(0) += 1;
                            if status == reqwest::StatusCode::SERVICE_UNAVAILABLE {
                                if self.strict_head {
                                    live_scope_handoff::check_unavailable(&body);
                                } else {
                                    assert_eq!(body["error"], "CHAIN_NOT_READY");
                                }
                                if min_seq.is_none() {
                                    break body;
                                }
                            } else if status == reqwest::StatusCode::CONFLICT {
                                record_conflict(&body, "quote", &mut conflicts);
                            } else if measure_mode() && budget_exhausted(status.as_u16(), &body) {
                                // Keep the original 30 second retry deadline for saturated hosts.
                            } else {
                                assert_eq!(status, reqwest::StatusCode::OK, "{body}");
                                if self.strict_head {
                                    timing = live_scope_handoff::check_head(&body, sent);
                                }
                                let seq = body["snapshotRef"]["journal_seq"].as_u64().unwrap();
                                if let Some(floor) = &mut self.scope_floor {
                                    live_scope_handoff::check_advance(floor, &body["snapshotRef"]);
                                    *floor = body["snapshotRef"].clone();
                                }
                                latest_seq = Some(seq);
                                if min_seq.is_some_and(|minimum| seq >= minimum) {
                                    if self.strict_head && results.is_empty() {
                                        refusal = live_scope_handoff::zero_slot_probe(self, &request, &body).await;
                                        if refusal.is_none() {
                                            tokio::time::sleep(Duration::from_millis(50)).await;
                                            continue;
                                        }
                                    }
                                    let Some(one_hop) = &one_hop else {
                                        break body;
                                    };
                                    let one_hop_sent = xone_observability::now_ms();
                                    let one_hop_started = Instant::now();
                                    let response = self
                                        .client
                                        .post(format!("{}{path}", self.url))
                                        .json(one_hop)
                                        .send()
                                        .await
                                        .unwrap();
                                    let one_hop_status = response.status();
                                    let restricted: Value = response.json().await.unwrap();
                                    self.record_measurement("one_hop", one_hop_sent, one_hop_started, one_hop_status.as_u16(), &restricted);
                                    match (one_hop_status, restricted["error"].as_str()) {
                                        (reqwest::StatusCode::NOT_FOUND, Some("NO_ROUTE")) => {
                                            break body
                                        }
                                        (
                                            reqwest::StatusCode::SERVICE_UNAVAILABLE,
                                            Some("CHAIN_NOT_READY"),
                                        ) => {}
                                        (reqwest::StatusCode::CONFLICT, _) => {
                                            record_conflict(&restricted, "one_hop", &mut conflicts);
                                        }
                                        (status, _) if measure_mode() && budget_exhausted(status.as_u16(), &restricted) => {}
                                        _ => panic!(
                                            "unexpected one-hop quote: {one_hop_status} {restricted}"
                                        ),
                                    }
                                }
                            }
                        } else {
                            *outcomes.entry((0, "request failed".into())).or_insert(0) += 1;
                        }
                        tokio::time::sleep(Duration::from_millis(250)).await;
                    }
                })
                .await;
                let quote = attempt.unwrap_or_else(|_| {
                    panic!(
                        "Router quote did not reach expected state: {request}; minimum journal \
                         sequence {min_seq:?}, latest observed {latest_seq:?}, outcomes {outcomes:?}, \
                         conflicts {conflicts:?}"
                    )
                });
                assert_eq!(quote["chainKey"], chain_key);
                let status = if min_seq.is_some() { 200 } else { 503 };
                let mut case = json!({"request":request,"http_status":status,"conflicts":conflicts});
                if self.strict_head {
                    case["timing"] = timing;
                    if let Some(rejection) = refusal {
                        case["zero_slot_probe"] = rejection;
                    }
                }
                if min_seq.is_some() {
                    assert_eq!(quote["estimateOnly"], true);
                    assert_eq!(quote["kind"], request["kind"]);
                    let reference = &quote["snapshotRef"];
                    let seq = reference["journal_seq"].as_u64().unwrap();
                    let journal: Vec<xone_domain::Record> = self
                        .client
                        .get(format!(
                            "{parser_url}/internal/chains/{}/journal?after={}",
                            chain_key,
                            seq.checked_sub(1).unwrap()
                        ))
                        .send()
                        .await
                        .unwrap()
                        .error_for_status()
                        .unwrap()
                        .json()
                        .await
                        .unwrap();
                    let owner = journal.first().expect("missing quoted Parser record");
                    assert_eq!(owner.kind, "ONLINE_BASELINE_COMMIT");
                    assert_eq!(*reference, json!(owner.reference));
                    owner.validate_payload().unwrap();
                    route.check_path(&quote, &owner.pools, path == "/v1/quote-exact-out");
                    case["owner_snapshot"] = json!({
                        "reference": owner.reference,
                        "pools": owner.pools,
                    });
                } else {
                    assert!(quote.get("routes").is_none());
                    assert!(quote.get("snapshotRef").is_none());
                }
                case["response"] = quote;
                results.push(case);
            }
        }
        results
    }
}

fn snapshot_proof(snapshot: &Value, directory: &Path) -> (StreamEvidence, BankManifest) {
    let evidence: StreamEvidence =
        serde_json::from_str(snapshot["source"].as_str().unwrap()).unwrap();
    let slot = snapshot["reference"]["block"]["number_or_slot"]
        .as_u64()
        .unwrap();
    let path = directory.join(format!(
        "{}-{slot}-{}.json",
        evidence.session_id, evidence.bank_id
    ));
    let manifest: BankManifest = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        xone_domain::hash(&manifest).unwrap(),
        evidence.manifest_sha256
    );
    assert_eq!(
        manifest.bank.blockhash,
        snapshot["reference"]["block"]["hash"]
    );
    (evidence, manifest)
}

async fn airdrop(rpc: &Rpc, rpc_url: &str, key: &str, lamports: u64) -> (String, u64) {
    let result = rpc
        .call(rpc_url, "requestAirdrop", json!([key, lamports]))
        .await
        .unwrap();
    let signature = result.as_str().unwrap().to_owned();
    let slot = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let statuses = rpc
                .call(rpc_url, "getSignatureStatuses", json!([[signature]]))
                .await
                .unwrap();
            let status = &statuses["value"][0];
            if let Some(slot) = status["slot"].as_u64() {
                assert!(status["err"].is_null(), "transaction failed: {status}");
                break slot;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("airdrop was not observed by the local validator");
    (signature, slot)
}

fn native_manifest_identity(filename: &str) -> (&str, u64, u64) {
    let mut parts = filename.strip_suffix(".json").unwrap().rsplitn(3, '-');
    let bank_id = parts.next().unwrap().parse().unwrap();
    let slot = parts.next().unwrap().parse().unwrap();
    let session = parts.next().unwrap();
    assert!(!session.is_empty() && session.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'));
    (session, slot, bank_id)
}

struct DurableReplayRefs {
    banks: BTreeMap<(u64, String), DurableReplayBank>,
    sealed_heads: BTreeMap<(String, u64), (u64, String)>,
}

struct DurableReplayBank {
    reference: Value,
    archive: Option<PathBuf>,
}

fn read_replay_segment(path: &Path) -> Option<Value> {
    let bytes = match fs::read(path.join("OWNER_SEGMENT.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return None,
        Err(error) => panic!("owner replay archive: {error}"),
    };
    let mut sealed: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(sealed["version"], 1);
    let checksum = sealed["checksum"].as_str().unwrap().to_owned();
    sealed["checksum"] = json!("");
    assert_eq!(xone_domain::hash(&sealed).unwrap(), checksum);
    Some(sealed)
}

fn durable_replay_refs(output: &Path, first: u64, last: u64) -> DurableReplayRefs {
    let state = output.join("state");
    let owner = rocksdb::DB::open_for_read_only(
        &rocksdb::Options::default(),
        state.join("solana-localnet"),
        false,
    )
    .unwrap();
    // The owner records these refs in the same batch as the checkpoint. Read
    // active refs first: rotation can release them only after sealing the archive.
    let ledger: Value =
        serde_json::from_slice(&owner.get(b"scope/ledger-v1").unwrap().unwrap()).unwrap();
    let mut banks = BTreeMap::<(u64, String), DurableReplayBank>::new();
    let mut sealed_heads = BTreeMap::new();
    let mut include = |reference: &Value, archive: Option<&Path>| {
        let name = reference["filename"].as_str().unwrap();
        let (_, slot, _) = native_manifest_identity(name);
        if (first..=last).contains(&slot) {
            let hash = reference["blockhash"].as_str().unwrap();
            let bank = banks.entry((slot, hash.into())).or_insert_with(|| DurableReplayBank {
                reference: reference.clone(),
                archive: archive.map(Path::to_path_buf),
            });
            assert_eq!(bank.reference["filename"], reference["filename"]);
            assert_eq!(bank.reference["sha256"], reference["sha256"]);
            if let Some(path) = archive {
                assert!(bank.archive.as_deref().is_none_or(|existing| existing == path));
                bank.archive = Some(path.to_path_buf());
            }
        }
    };
    for reference in ledger["manifests"].as_object().unwrap().values() {
        include(reference, None);
    }
    let archives = state.join("yellowstone/solana-localnet.archives");
    match fs::read_dir(archives) {
        Ok(segments) => {
            for segment in segments {
                let path = segment.unwrap().path();
                let Some(sealed) = read_replay_segment(&path) else {
                    continue;
                };
                let commit = &sealed["commit"];
                let session = commit["session_id"].as_str().unwrap();
                let slot = commit["bank"]["slot"].as_u64().unwrap();
                let bank_id = commit["bank"]["bank_id"].as_u64().unwrap();
                let hash = commit["blockhash"].as_str().unwrap();
                if let Some((previous_id, previous_hash)) =
                    sealed_heads.insert((session.to_owned(), slot), (bank_id, hash.to_owned()))
                {
                    assert_eq!((previous_id, previous_hash.as_str()), (bank_id, hash));
                }
                for reference in sealed["native_refs"].as_array().unwrap() {
                    include(reference, Some(&path));
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {},
        Err(error) => panic!("owner replay archive directory: {error}"),
    }
    DurableReplayRefs { banks, sealed_heads }
}

fn read_owner_replay_manifest(output: &Path, bank: &DurableReplayBank, max_bytes: usize) -> BankManifest {
    let filename = bank.reference["filename"].as_str().unwrap();
    let active = output.join("state/yellowstone/solana-localnet");
    let read = |directory: &Path| match read_bounded(&directory.join(filename), max_bytes) {
        Ok(manifest) => Some(manifest),
        Err(error) if error.0 == "BANK_AUTHORITY_UNAVAILABLE" => None,
        Err(error) => panic!("failed to read owner replay manifest {filename}: {error}"),
    };
    let read_sealed = |path: &Path| {
        read(&path.join("NATIVE_MANIFESTS")).unwrap_or_else(|| {
            panic!("owner replay manifest {filename} is missing from {}", path.display())
        })
    };
    if let Some(archive) = &bank.archive {
        return read_sealed(archive);
    }

    // Sealing copies the captured proof before removing it, then moves the
    // completed segment into the archive. Look in that same order.
    for directory in ["CAPTURED_MANIFESTS", "NATIVE_MANIFESTS"] {
        if let Some(manifest) = read(&active.join(directory)) {
            return manifest;
        }
    }
    match fs::read_dir(active.with_extension("archives")) {
        Ok(segments) => {
            for segment in segments {
                let path = segment.unwrap().path();
                if let Some(sealed) = read_replay_segment(&path) {
                    if let Some(reference) = sealed["native_refs"].as_array().unwrap().iter().find(|reference| {
                        reference["filename"] == filename
                    }) {
                        assert_eq!(reference["sha256"], bank.reference["sha256"]);
                        assert_eq!(reference["blockhash"], bank.reference["blockhash"]);
                        return read_sealed(&path);
                    }
                }
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => panic!("owner replay archive directory: {error}"),
    }
    panic!("owner replay manifest {filename} is missing from both capture and archive");
}

pub(super) fn raydium_without_creator_fees() -> Fixture {
    let mut fixture = Fixture::new();
    let state = fixture.data(0);
    for offset in [373, 381, 397, 405] {
        put_u64(state, offset, 0);
    }
    state[389] = 0;
    state[390] = 0;
    fixture
}

fn add_raydium_clmm_fixture(fixture: &mut Fixture) -> xone_config::PoolConfig {
    let clmm_fixture: Value = serde_json::from_str(include_str!(
        "../../../../test/fixtures/solana/rayclmm-base.json"
    ))
    .unwrap();
    let mut clmm: xone_config::PoolConfig =
        serde_json::from_value(clmm_fixture["pool_config"].clone()).unwrap();
    let clmm_config = clmm.raydium_clmm.as_mut().unwrap();
    clmm_config.expected_deployed_slot = 0;
    clmm_config.expected_token_program_code_sha256 = fixture
        .pool
        .raydium_cpmm
        .as_ref()
        .unwrap()
        .expected_token_program_code_sha256
        .clone();
    for (key, row) in clmm_fixture["rpc_accounts"].as_object().unwrap() {
        if key == CLOCK || key == TOKEN_PROGRAM {
            continue;
        }
        let mut account = RpcAccount::decode(row).unwrap();
        account.lamports = 100_000_000;
        let data = &mut account.data;
        if *key == clmm_config.expected_programdata {
            put_u64(data, 4, 0);
        }
        // Rebase recent_epoch fields to the local validator's genesis epoch.
        if *key == clmm.id {
            put_u64(data, 1088, 0);
        } else if *key == clmm.accounts[6] {
            put_u64(data, 9, 0);
        } else if data.len() == 10_240 {
            put_u64(data, 10125, 0);
        }
        assert!(fixture.accounts.insert(key.clone(), account).is_none());
    }
    let clock = &mut fixture.accounts.get_mut(CLOCK).unwrap().data;
    let startup_slot = u64::from_le_bytes(clock[..8].try_into().unwrap());
    put_u64(clock, 16, 0);
    decode_raydium_clmm(&fixture.chain, &clmm, &fixture.accounts, startup_slot)
        .expect("Raydium CLMM fixture must decode at the local genesis epoch");
    clmm
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the pinned patched Agave validator and matching Yellowstone plugin"]
async fn native_validator_stream_publishes_consecutive_frozen_banks() {
    run_native_validator(NativeCase::TwoPools).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the pinned patched Agave validator, Yellowstone plugin and Router"]
async fn native_validator_publishes_three_protocol_quotes() {
    assert!(std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER").is_some());
    run_native_validator(NativeCase::ThreePools).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the pinned patched Agave validator, Yellowstone plugin and Router"]
async fn native_validator_expands_two_to_three_protocol_quotes() {
    assert!(std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER").is_some());
    run_native_validator(NativeCase::Expand).await;
}

enum NativeCase {
    TwoPools,
    ThreePools,
    Expand,
}

#[path = "live_scope_handoff.rs"]
mod live_scope_handoff;

async fn run_native_validator(case: NativeCase) {
    let output = PathBuf::from(std::env::var_os("XONE_LIVE_YELLOWSTONE_OUTPUT").unwrap());
    let binary = PathBuf::from(std::env::var_os("XONE_LIVE_YELLOWSTONE_VALIDATOR").unwrap());
    let plugin = PathBuf::from(std::env::var_os("XONE_LIVE_YELLOWSTONE_PLUGIN").unwrap());
    assert!(output.is_absolute() && binary.is_absolute() && plugin.is_absolute());
    fs::create_dir(&output).unwrap();
    let accounts_dir = output.join("accounts");
    let manifests = output.join("manifests");
    fs::create_dir(&accounts_dir).unwrap();
    fs::create_dir(&manifests).unwrap();
    let mut fixture = raydium_without_creator_fees();
    put_u64(
        &mut fixture.accounts.get_mut(PROGRAMDATA).unwrap().data,
        4,
        0,
    );
    let raydium_config = fixture.pool.raydium_cpmm.as_mut().unwrap();
    raydium_config.expected_deployed_slot = 0;
    let mut orca =
        orca_support::Fixture::with_pair(false, fixture.pool.token1.clone(), orca_support::key(24));
    let orca_config = orca.pool.orca_whirlpool.as_mut().unwrap();
    orca_config.expected_deployed_slot = 0;
    orca_config.expected_token_program_code_sha256 =
        raydium_config.expected_token_program_code_sha256.clone();
    put_u64(
        &mut orca.accounts.get_mut(orca_support::PD).unwrap().data,
        4,
        0,
    );
    // The two pools share a mint and the SPL Token executable.
    for (key, account) in orca.accounts {
        fixture.accounts.entry(key).or_insert(account);
    }
    let clmm = (!matches!(case, NativeCase::TwoPools)).then(|| add_raydium_clmm_fixture(&mut fixture));
    fixture.accounts.remove(CLOCK).unwrap();
    let mut chain = fixture.chain;
    chain.key = "solana:localnet".into();
    chain.owner_service = "chain-parser-rust".into();
    chain.pools = vec![fixture.pool, orca.pool];
    chain.pools.extend(clmm);
    let accounts = fixture.accounts;
    for (key, account) in &accounts {
        write_json(
            &accounts_dir.join(format!("{key}.json")),
            &json!({
                "pubkey": key,
                "account": {
                    "owner": account.owner, "lamports": account.lamports,
                    "executable": account.executable,
                    "rentEpoch": 0, "data": [STANDARD.encode(&account.data), "base64"],
                },
            }),
        );
    }
    let rpc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let grpc_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let faucet_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let rpc_port = rpc_listener.local_addr().unwrap().port();
    let grpc_address = grpc_listener.local_addr().unwrap();
    let faucet_port = faucet_listener.local_addr().unwrap().port();
    drop(rpc_listener);
    drop(grpc_listener);
    let rpc_url = format!("http://127.0.0.1:{rpc_port}");
    let rpc = Rpc {
        http: reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(3))
            .build()
            .unwrap(),
        max_bytes: 4 * 1024 * 1024,
    };
    let mut boot = start_validator(&binary, &output, rpc_port, 0, None);
    chain.genesis_hash = wait_genesis(&rpc, &rpc_url, &mut boot).await;
    drop(boot);
    chain.rpc_urls = vec![rpc_url.clone()];

    let catalog_file = output.join("catalog.json");
    let catalog = AdmittedCatalog {
        capture_execution_accounts: false,
        version: 1,
        revision: 1,
        chain_key: chain.key.clone(),
        genesis_hash: chain.genesis_hash.clone(),
        pools: chain.pools.clone(),
    };
    write_json(&catalog_file, &catalog);
    let source_file = output.join("native-source.json");
    write_json(
        &source_file,
        &json!({
            "chain_key":chain.key, "genesis_hash":chain.genesis_hash, "source_id":"local-agave-geyser",
            "catalog_file":catalog_file, "manifest_directory":manifests, "max_bytes":33_554_432,
            "max_updates":65_536, "max_banks":256, "max_sessions":4,
        }),
    );
    write_json(
        &output.join("geyser.json"),
        &json!({
            "libpath":plugin, "tokio":{"worker_threads":2},
            "grpc":{"listen":[{"address":grpc_address.to_string()}], "replay_stored_slots":192},
        }),
    );
    drop(faucet_listener);
    let mut validator =
        start_validator(&binary, &output, rpc_port, faucet_port, Some(&source_file));
    assert_eq!(
        wait_genesis(&rpc, &rpc_url, &mut validator).await,
        chain.genesis_hash
    );

    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    cfg.config.state.path = output.join("state").to_string_lossy().into_owned();
    cfg.config.startup.max_baseline_age_ms = 180_000;
    cfg.config.control.lease_ttl_ms = 20_000;
    cfg.config.chains = vec![chain.clone()];
    // The disconnect fixture intentionally forwards a single connection.
    // Scope expansion needs simultaneous owner and candidate subscriptions.
    let relay = match case {
        NativeCase::Expand => None,
        _ => Some(GrpcRelay::start(grpc_address).await),
    };
    let endpoint = relay.as_ref().map_or(grpc_address, |relay| relay.address);
    // Budget for staged Clock writes and the finalized backlog on reconnect.
    cfg.config.yellowstone.insert(
        chain.key.clone(),
        serde_json::from_value(json!({
            "endpoint":format!("http://{endpoint}"), "source_id":"local-agave-geyser",
            "proto_commit":PROJECTION_SCHEMA_COMMIT, "allow_loopback_plaintext":true,
            "connect_timeout_ms":3000, "idle_timeout_ms":45000, "wal_ack_timeout_ms":3000,
            "reconnect_delay_ms":100, "max_frame_bytes":4194304, "max_wal_bytes":67108864,
            "max_wal_records":10000, "max_replay_records":512, "max_replay_slots":128,
            "max_stream_bytes":33554432, "max_stream_slots":128, "max_stream_updates":65536,
            "max_manifest_bytes":4194304, "max_catalog_pools":16,
            "manifest_directory":manifests, "catalog_file":catalog_file,
            "require_native_receipt_details_witness":true,
        }))
        .unwrap(),
    );
    cfg.config.logging.level = "info".into();
    if matches!(case, NativeCase::Expand) {
        if std::env::var("XONE_LIVE_YELLOWSTONE_PHASE_TRACE").as_deref() == Ok("1") {
            cfg.config.logging.trace_sample_every = Some(1);
        }
        // The catalog admits all three pools, but the startup scope subscribes
        // to only two. This witness is local to the validator, not independent.
        cfg.config.chains[0].pools.truncate(2);
        cfg.config.yellowstone.get_mut(&chain.key).unwrap().finalized_witness_rpc_urls =
            vec![rpc_url.clone()];
    }
    write_json(&output.join("parser-config.json"), &json!(&cfg.config));
    let mut parser = Parser::new(cfg.clone()).unwrap();
    parser.logger = xone_observability::Logger::with_writer(
        &cfg,
        Box::new(File::create(output.join("parser.log")).unwrap()),
    );
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let baseline_url = format!("{url}/internal/chains/{}/baseline", chain.key);
    let baseline = || async { rpc.http.get(&baseline_url).send().await.unwrap() };
    let mut router = std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER")
        .map(|binary| {
            let strict_head = matches!(case, NativeCase::Expand)
                && std::env::var("XONE_LIVE_YELLOWSTONE_STRICT_HEAD").as_deref() == Ok("1");
            Router::start_with_policy(Path::new(&binary), &output, &url, &chain, strict_head)
        });

    let mut snapshots: Vec<Value> = Vec::new();
    let slots = tokio::time::timeout(Duration::from_secs(90), async {
        let mut slots: Vec<u64> = Vec::new();
        loop {
            let response = baseline().await;
            if response.status().is_success() {
                let snapshot: Value = response.json().await.unwrap();
                let slot = snapshot["reference"]["block"]["number_or_slot"]
                    .as_u64()
                    .unwrap();
                if slots.last().is_none_or(|previous| slot > *previous) {
                    if slots.last().is_some_and(|previous| slot != previous + 1) {
                        slots.clear();
                        snapshots.clear();
                    }
                    slots.push(slot);
                    snapshots.push(snapshot);
                    if slots.len() == 3 {
                        return slots;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "live parser stream status: {:?}",
            parser.stream_status(&chain.key)
        )
    });

    if matches!(case, NativeCase::Expand) {
        live_scope_handoff::check(
            &output, &chain, &parser, &url, &rpc, router.as_mut().unwrap(), snapshots.last().unwrap(),
        ).await;
        parser.close().await;
        http.close().await;
        return;
    }

    let relay = relay.unwrap();
    let mut previous_cursor = 0;
    let mut session = None;
    let mut blocks = Vec::with_capacity(slots.len());
    for (slot, snapshot) in slots.iter().zip(&snapshots) {
        let pools = snapshot["pools"].as_array().unwrap();
        assert_eq!(pools.len(), chain.pools.len());
        for pool in &chain.pools {
            assert!(pools.iter().any(|decoded| {
                decoded["pool_id"] == pool.id && decoded["protocol"] == pool.protocol
            }));
        }
        let (evidence, manifest) = snapshot_proof(snapshot, &manifests);
        assert_eq!(evidence.source_id, "local-agave-geyser");
        assert_eq!(evidence.proto_commit, PROJECTION_SCHEMA_COMMIT);
        assert_eq!(
            session.get_or_insert_with(|| evidence.session_id.clone()),
            &evidence.session_id,
        );
        assert!(evidence.wal_cursor > previous_cursor);
        previous_cursor = evidence.wal_cursor;
        assert_eq!(manifest.genesis_hash, chain.genesis_hash);
        assert_eq!(manifest.parent_accounts.len(), accounts.len() + 1);
        assert_eq!(manifest.final_versions.len(), accounts.len() + 1);
        for account in &manifest.parent_accounts {
            let data = STANDARD.decode(&account.data_base64).unwrap();
            if account.pubkey == CLOCK {
                assert_eq!(
                    u64::from_le_bytes(data[..8].try_into().unwrap()),
                    manifest.parent.slot
                );
                continue;
            }
            let seeded = &accounts[&account.pubkey];
            assert_eq!(account.owner, seeded.owner);
            assert_eq!(account.executable, seeded.executable);
            assert_eq!(data, seeded.data);
        }
        let block = rpc
            .call(
                &rpc_url,
                "getBlock",
                json!([slot, {
                    "commitment":"finalized", "transactionDetails":"none", "rewards":false,
                }]),
            )
            .await
            .unwrap();
        assert_eq!(block["blockhash"], snapshot["reference"]["block"]["hash"]);
        assert_eq!(block["blockhash"], manifest.bank.blockhash);
        assert_eq!(block["previousBlockhash"], manifest.parent.blockhash);
        blocks.push(block);
    }
    let keys = accounts.keys().collect::<Vec<_>>();
    let rpc_accounts = rpc.call(&rpc_url, "getMultipleAccounts", json!([keys, {
        "commitment":"finalized", "encoding":"base64", "minContextSlot":slots.last().unwrap(),
    }])).await.unwrap();
    let returned = rpc_accounts["value"].as_array().unwrap();
    assert_eq!(returned.len(), accounts.len());
    for (value, expected) in returned.iter().zip(accounts.values()) {
        assert_eq!(value["owner"], expected.owner);
        assert_eq!(value["executable"], expected.executable);
        let data = value["data"][0].as_str().unwrap();
        assert_eq!(STANDARD.decode(data).unwrap(), expected.data);
    }
    write_json(&output.join("accepted-snapshots.json"), &snapshots);
    write_json(&output.join("rpc-blocks.json"), &blocks);
    write_json(&output.join("rpc-accounts.json"), &rpc_accounts);
    let changed_key = keys[0];
    let original_lamports = returned[0]["lamports"].as_u64().unwrap();
    let increment = 1_234_567;
    let (signature, write_slot) = airdrop(&rpc, &rpc_url, changed_key, increment).await;
    let snapshot = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let response = baseline().await;
            if response.status().is_success() {
                let snapshot: Value = response.json().await.unwrap();
                if let Some(slot) = snapshot["reference"]["block"]["number_or_slot"].as_u64() {
                    assert!(
                        slot <= write_slot,
                        "parser skipped changed bank {write_slot}, most recent slot {slot}: {:?}",
                        parser.stream_status(&chain.key)
                    );
                    if slot == write_slot {
                        break snapshot;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "changed bank {write_slot}: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    let (evidence, manifest) = snapshot_proof(&snapshot, &manifests);
    assert_eq!(
        session.as_ref(),
        Some(&evidence.session_id),
        "parser changed session before publishing the write"
    );
    assert!(evidence.wal_cursor > previous_cursor);
    let writes: Vec<_> = manifest
        .native_writes
        .iter()
        .filter(|a| &a.pubkey == changed_key)
        .collect();
    assert_eq!(writes.len(), 1);
    let write = writes[0];
    assert_eq!(write.lamports, original_lamports + increment);
    assert_eq!(write.write_slot, write_slot);
    assert_eq!(write.write_bank_id, evidence.bank_id);
    assert_eq!(
        bs58::encode(
            STANDARD
                .decode(write.txn_signature_base64.as_ref().unwrap())
                .unwrap()
        )
        .into_string(),
        signature
    );
    let block = rpc
        .call(
            &rpc_url,
            "getBlock",
            json!([write_slot, {
                "commitment":"finalized", "transactionDetails":"signatures", "rewards":false,
            }]),
        )
        .await
        .unwrap();
    assert_eq!(block["blockhash"], manifest.bank.blockhash);
    assert!(block["signatures"]
        .as_array()
        .unwrap()
        .contains(&json!(signature)));
    let updated = rpc
        .call(
            &rpc_url,
            "getAccountInfo",
            json!([changed_key, {
                "commitment":"finalized", "encoding":"base64", "minContextSlot":write_slot,
            }]),
        )
        .await
        .unwrap();
    assert_eq!(updated["value"]["lamports"], write.lamports);
    assert_eq!(updated["value"]["data"][0], write.data_base64);
    write_json(&output.join("changed-snapshot.json"), &snapshot);
    write_json(&output.join("changed-rpc-block.json"), &block);
    write_json(&output.join("changed-rpc-account.json"), &updated);
    if let Some(router) = &mut router {
        let min_seq = snapshot["reference"]["journal_seq"].as_u64().unwrap();
        let quotes = router.check_quotes(&url, &chain, Some(min_seq)).await;
        write_json(&output.join("initial-quotes.json"), &quotes);
    }

    tokio::time::timeout(Duration::from_secs(5), relay.pause())
        .await
        .unwrap();
    let finalized_slot = || async {
        rpc.call(&rpc_url, "getSlot", json!([{"commitment":"finalized"}]))
            .await
            .unwrap()
            .as_u64()
            .unwrap()
    };
    let before = finalized_slot().await;
    let replay_increment = 765_432;
    let (replay_signature, replay_write_slot) =
        airdrop(&rpc, &rpc_url, changed_key, replay_increment).await;
    assert!(
        replay_write_slot > before,
        "transfer must be inside the disconnected interval"
    );
    let source_before_reconnect = parser.stream_status(&chain.key).unwrap();
    assert_eq!(source_before_reconnect.session_id, evidence.session_id);
    let held = baseline().await;
    if held.status().is_success() {
        assert!(
            held.json::<Value>().await.unwrap()["reference"]["block"]["number_or_slot"]
                .as_u64()
                .is_some_and(|slot| slot < replay_write_slot)
        );
    } else {
        assert_eq!(held.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
    }
    let required_finalized = (before + 3).max(replay_write_slot + 1);
    let mut last_finalized = before;
    // A fresh transaction still needs validator finality, even when older
    // finalized slots are already advancing. Keep this within the relay's
    // 45-second stream idle budget.
    let after = tokio::time::timeout(Duration::from_secs(40), async {
        loop {
            last_finalized = finalized_slot().await;
            if last_finalized >= required_finalized {
                break last_finalized;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!("validator finalized only {last_finalized}, required {required_finalized}")
    });
    write_json(
        &output.join("replay-interval.json"),
        &json!({
            "before": before, "through": after, "write_slot": replay_write_slot, "signature": replay_signature,
        }),
    );
    relay.disconnect().await;
    let replay_status = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let status = parser.stream_status(&chain.key).unwrap();
            if status.session_id != evidence.session_id && status.session_committed {
                break status;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "retained replay status: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    assert!(
        replay_status.replay_sufficient,
        "retained replay lost its parent: {replay_status:?}; parser events: {:?}",
        fs::read_to_string(output.join("parser.log"))
            .unwrap()
            .lines()
            .filter(|line| line.contains("yellowstone_reanchor_required"))
            .collect::<Vec<_>>()
    );
    let from = replay_status.requested_from_slot.unwrap();
    assert!(from <= before + 1);
    assert!(replay_status
        .replay_first_available_slot
        .is_none_or(|floor| floor <= from));
    write_json(
        &output.join("replay-status.json"),
        &serde_json::to_value(&replay_status).unwrap(),
    );
    // A finalized publication can cover preceding intermediate Banks without
    // publishing a separate ready snapshot for each of them.
    // Allow a full debug-build replay across WAL rotation, while still failing
    // promptly when the owner journal stops advancing.
    let mut sequence = snapshot["reference"]["journal_seq"].as_u64().unwrap();
    let mut published_slot = snapshot["reference"]["block"]["number_or_slot"].as_u64().unwrap();
    let mut journal = Vec::new();
    let covered = tokio::time::timeout(Duration::from_secs(150), async {
        let mut last_progress = tokio::time::Instant::now();
        loop {
            let page: Vec<Value> = reqwest::get(format!(
                "{url}/internal/chains/{}/journal?after={sequence}",
                chain.key
            ))
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
            for row in page {
                let next = row["reference"]["journal_seq"].as_u64().unwrap();
                assert!(next > sequence, "owner journal cursor did not advance");
                sequence = next;
                if row["kind"] == "ONLINE_BASELINE_COMMIT" {
                    let slot = row["reference"]["block"]["number_or_slot"].as_u64().unwrap();
                    if slot > published_slot {
                        published_slot = slot;
                        last_progress = tokio::time::Instant::now();
                    }
                }
                journal.push(row);
            }
            if published_slot >= after {
                return true;
            }
            if last_progress.elapsed() >= Duration::from_secs(45) {
                return false;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or(false);
    write_json(&output.join("replay-journal.json"), &json!(journal));
    assert!(covered,
        "owner published through slot {published_slot} at sequence {sequence}, needed retained slot {after}: {:?}",
        parser.stream_status(&chain.key),
    );
    let owner_refs = durable_replay_refs(&output, from, after);
    let max_manifest_bytes = cfg.config.yellowstone[&chain.key].max_manifest_bytes;
    let recovered_parent = if from == write_slot + 1 {
        &snapshot["reference"]["block"]
    } else {
        journal
            .iter()
            .find(|row| {
                row["kind"] == "ONLINE_BASELINE_COMMIT"
                    && row["reference"]["block"]["number_or_slot"] == from - 1
            })
            .map(|row| &row["reference"]["block"])
            .expect("replay parent must be present in the owner journal")
    };
    let mut verified_banks = Vec::new();
    let mut previous_bank = None;
    let mut previous_session = replay_status.session_id.as_str();
    let mut published = BTreeMap::new();
    let mut previous_published_slot = from - 1;
    for row in journal.iter().filter(|row| row["kind"] == "ONLINE_BASELINE_COMMIT") {
        let reference = &row["reference"];
        let slot = reference["block"]["number_or_slot"].as_u64().unwrap();
        if (from..=after).contains(&slot) {
            assert!(slot > previous_published_slot, "owner published slot {slot} out of order or twice");
            previous_published_slot = slot;
            published.insert(slot, reference);
        }
    }
    let final_lamports = write.lamports + replay_increment;
    for slot in from..=after {
        let block = rpc.call(&rpc_url, "getBlock", json!([slot, {
            "commitment":"finalized", "transactionDetails":"full", "encoding":"json",
            "maxSupportedTransactionVersion":1, "rewards":false,
        }])).await.unwrap();
        let blockhash = block["blockhash"].as_str().unwrap();
        let reference = published.get(&slot).copied();
        if let Some(reference) = reference {
            assert_eq!(reference["block"]["hash"], blockhash);
        }
        let owner_bank = owner_refs.banks.get(&(slot, blockhash.into()))
            .unwrap_or_else(|| panic!("owner did not durably reference replayed slot {slot}"));
        let owner_ref = &owner_bank.reference;
        let filename = owner_ref["filename"].as_str().unwrap();
        let (session, bound_slot, bank_id) = native_manifest_identity(filename);
        let proof = read_owner_replay_manifest(&output, owner_bank, max_manifest_bytes);
        assert_eq!(proof.session_id, session);
        assert_eq!((proof.bank.slot, proof.bank.bank_id), (bound_slot, bank_id));
        assert_eq!(proof.bank.blockhash, blockhash);
        assert_eq!(proof.version, 5);
        assert_eq!(proof.source_id, evidence.source_id);
        assert_eq!(proof.chain_key, chain.key);
        assert_eq!(proof.genesis_hash, chain.genesis_hash);
        assert_eq!(proof.catalog_identity, evidence.catalog_identity);
        let manifest_sha256 = xone_domain::hash(&proof).unwrap();
        assert_eq!(owner_ref["sha256"], manifest_sha256);
        assert_eq!(owner_ref["blockhash"], blockhash);
        assert_eq!(owner_ref["catalog_identity"], proof.catalog_identity);
        if slot == from {
            assert_eq!(session, replay_status.session_id);
        } else if session != previous_session {
            // Normal WAL rotation renews the native session. Continuation must
            // begin immediately after the old session's sealed owner head.
            assert_eq!(
                owner_refs.sealed_heads.get(&(previous_session.into(), slot - 1))
                    .map(|(bank_id, hash)| (*bank_id, hash.as_str())),
                Some((proof.parent.bank_id, proof.parent.blockhash.as_str())),
                "replay session changed without a matching sealed parent at slot {slot}"
            );
            previous_session = session;
        }
        if let Some(previous) = previous_bank {
            assert_eq!(proof.parent.anchor(), previous);
        } else {
            assert_eq!(proof.parent.slot + 1, slot);
            assert_eq!(
                proof.parent.blockhash,
                recovered_parent["hash"].as_str().unwrap()
            );
        }
        previous_bank = Some(proof.bank.anchor());
        assert_eq!(block["parentSlot"], proof.parent.slot);
        assert_eq!(block["previousBlockhash"], proof.parent.blockhash);
        let transactions = block["transactions"].as_array().unwrap();
        let native = proof
            .native_transactions
            .as_ref()
            .expect("missing frozen Bank transactions");
        assert_eq!(native.transaction_count, transactions.len() as u64);
        assert!(native.ordered_receipt_details_sha256.is_some());
        let ordered = transactions.iter().map(|transaction| {
            let mut bytes = [0; 64];
            let count = bs58::decode(transaction["transaction"]["signatures"][0].as_str().unwrap())
                .onto(&mut bytes[..])
                .unwrap();
            assert_eq!(count, bytes.len());
            let metadata = &transaction["meta"];
            let error = metadata.get("err").unwrap();
            let receipt = xone_bank_source::receipt_core_digest(
                metadata["fee"].as_u64().unwrap(),
                metadata["computeUnitsConsumed"].as_u64().unwrap(),
                metadata["costUnits"].as_u64(),
                (!error.is_null()).then_some(error),
                &serde_json::from_value::<Vec<u64>>(metadata["preBalances"].clone()).unwrap(),
                &serde_json::from_value::<Vec<u64>>(metadata["postBalances"].clone()).unwrap(),
            );
            (bytes, receipt)
        }).collect::<Vec<_>>();
        assert_eq!(
            native.ordered_signatures_sha256,
            xone_bank_source::ordered_transaction_digest(
                slot, proof.bank.bank_id, blockhash, native.transaction_count,
                ordered.iter().map(|(signature, _)| *signature),
            )
        );
        assert_eq!(
            native.ordered_receipts_sha256.as_deref(),
            Some(xone_bank_source::ordered_receipt_digest(
                slot, proof.bank.bank_id, blockhash, native.transaction_count, ordered,
            ).as_str())
        );
        let parent = proof
            .parent_accounts
            .iter()
            .find(|account| &account.pubkey == changed_key)
            .unwrap();
        assert_eq!(
            parent.lamports,
            if slot > replay_write_slot {
                final_lamports
            } else {
                write.lamports
            }
        );
        if slot == replay_write_slot {
            let mut writes = proof
                .native_writes
                .iter()
                .filter(|account| &account.pubkey == changed_key);
            let replayed = writes
                .next()
                .expect("the disconnected write was not recovered");
            assert!(writes.next().is_none());
            assert_eq!(replayed.lamports, final_lamports);
            assert_eq!(replayed.data_base64, write.data_base64);
            let update = replayed.account().unwrap();
            assert_eq!(update.bank, proof.bank.anchor().bank);
            assert_eq!(
                bs58::encode(update.txn_signature.unwrap()).into_string(),
                replay_signature
            );
            assert!(transactions.iter().any(|transaction| {
                transaction["transaction"]["signatures"][0].as_str() == Some(replay_signature.as_str())
            }));
            let version = proof
                .final_versions
                .iter()
                .find(|version| &version.pubkey == changed_key)
                .unwrap();
            assert_eq!(version.write_version, update.write_version);
            assert_eq!(
                version.account_sha256,
                hex::encode(account_fingerprint(&update))
            );
            write_json(&output.join("replay-native-write.json"), replayed);
        }
        verified_banks.push(
            json!({"reference":reference,"owner_manifest":owner_ref,"manifest_sha256":manifest_sha256,
            "bank":proof.bank,"parent":proof.parent,"finalized_rpc":block}),
        );
    }
    assert!((from..=after).contains(&replay_write_slot));
    write_json(&output.join("replay-verified-banks.json"), &verified_banks);
    if let Some(router) = &mut router {
        let replayed = journal
            .iter()
            .find(|row| {
                row["kind"] == "ONLINE_BASELINE_COMMIT"
                    && row["reference"]["block"]["number_or_slot"].as_u64().unwrap() >= after
            })
            .unwrap();
        let min_seq = replayed["reference"]["journal_seq"].as_u64().unwrap();
        let quotes = router.check_quotes(&url, &chain, Some(min_seq)).await;
        write_json(&output.join("replayed-quotes.json"), &quotes);
    }

    drop(validator);
    tokio::time::timeout(Duration::from_secs(55), async {
        loop {
            let status = parser.stream_status(&chain.key).unwrap();
            if status.session_id != replay_status.session_id && !status.session_committed {
                assert!(!baseline().await.status().is_success());
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "source disconnect status: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    if let Some(router) = &mut router {
        let quotes = router.check_quotes(&url, &chain, None).await;
        write_json(&output.join("withdrawn-quotes.json"), &quotes);
    }
    let mut validator =
        start_validator(&binary, &output, rpc_port, faucet_port, Some(&source_file));
    assert_eq!(
        wait_genesis(&rpc, &rpc_url, &mut validator).await,
        chain.genesis_hash
    );
    let recovered = tokio::time::timeout(Duration::from_secs(90), async {
        loop {
            let response = baseline().await;
            if response.status().is_success() {
                let snapshot: Value = response.json().await.unwrap();
                let recovered: StreamEvidence =
                    serde_json::from_str(snapshot["source"].as_str().unwrap()).unwrap();
                if recovered.session_id != replay_status.session_id
                    && snapshot["reference"]["block"]["number_or_slot"]
                        .as_u64()
                        .unwrap()
                        > after
                {
                    break snapshot;
                }
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "restarted source status: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    let (replay_evidence, replay_manifest) = snapshot_proof(&recovered, &manifests);
    assert_ne!(replay_evidence.session_id, evidence.session_id);
    assert!(replay_evidence.wal_generation > evidence.wal_generation);
    assert!(
        recovered["reference"]["online_generation"]
            .as_u64()
            .unwrap()
            > snapshot["reference"]["online_generation"].as_u64().unwrap()
    );
    assert_eq!(replay_manifest.genesis_hash, chain.genesis_hash);
    let account = replay_manifest
        .parent_accounts
        .iter()
        .find(|a| &a.pubkey == changed_key)
        .unwrap();
    assert_eq!(account.lamports, final_lamports);
    let recovered_block = rpc
        .call(
            &rpc_url,
            "getBlock",
            json!([replay_manifest.bank.slot, {
                "commitment":"finalized", "transactionDetails":"none", "rewards":false,
            }]),
        )
        .await
        .unwrap();
    assert_eq!(recovered_block["blockhash"], replay_manifest.bank.blockhash);
    assert_eq!(
        recovered_block["previousBlockhash"],
        replay_manifest.parent.blockhash
    );
    write_json(&output.join("restarted-snapshot.json"), &recovered);
    write_json(&output.join("restarted-rpc-block.json"), &recovered_block);
    if let Some(router) = &mut router {
        let min_seq = recovered["reference"]["journal_seq"].as_u64().unwrap();
        let quotes = router.check_quotes(&url, &chain, Some(min_seq)).await;
        write_json(&output.join("restarted-quotes.json"), &quotes);
    }
    parser.close().await;
    http.close().await;
}

#[cfg(test)]
mod measurement_tests {
    use super::*;

    #[test]
    fn percentile_uses_nearest_rank() {
        let mut values = [10, 20, 30, 40];
        assert_eq!(percentile(&mut values, 50), Some(20));
        assert_eq!(percentile(&mut values, 95), Some(40));
    }

    #[test]
    fn budget_exhausted_requires_status_and_code() {
        assert!(budget_exhausted(504, &json!({"error":"BUDGET_EXHAUSTED"})));
        assert!(!budget_exhausted(503, &json!({"error":"BUDGET_EXHAUSTED"})));
        assert!(!budget_exhausted(504, &json!({"error":"OTHER"})));
    }

    #[test]
    fn summary_counts_status_and_success_samples() {
        let mut summary = MeasureSummary::default();
        summary.observe(200, None, 10);
        summary.observe(504, Some("BUDGET_EXHAUSTED"), 20);
        assert_eq!(summary.success, 1);
        assert_eq!(summary.states[&(504, "BUDGET_EXHAUSTED".into())], 1);
        assert_eq!(summary.percentile(50), Some(10));
    }
}
