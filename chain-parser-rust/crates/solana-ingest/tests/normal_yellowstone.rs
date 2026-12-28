//! Actual normal Parser, RocksDB and tonic gRPC, driven by an independent local
//! bank fixture. No supplier, token, live validator or mainnet access is required.
#[path = "support/live_validator.rs"]
mod live_validator;
#[cfg(feature = "external-authority-tests")]
#[path = "support/native_failover.rs"]
mod native_failover;
#[path = "support/normal_bank.rs"]
mod normal_bank;
#[path = "support/raydium_fixture.rs"]
#[allow(dead_code)]
mod raydium_fixture;
mod orca_support;
use base64::{engine::general_purpose::STANDARD, Engine};
use live_validator::ExpectedRoute;
use prost::Message;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    convert::Infallible,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};
use tonic::codegen::{http, Service};
use xone_config::ConfigSnapshot;
use xone_solana_ingest::{
    bank_manifest::*,
    rpc::Account,
    service::Parser,
    stream::*,
    verify_archived_bank, verify_archived_scope_handoff, verify_archived_segment, ArchivedBankPin,
    yellowstone::{RawCodec, SubscribeRequest},
};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Temp(PathBuf);
impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!(
            "xone-normal-grpc-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }
}
impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}
struct Connection {
    session: String,
    request: SubscribeRequest,
    send: tokio::sync::mpsc::Sender<Result<Vec<u8>, tonic::Status>>,
    client_requests: tokio::sync::mpsc::Receiver<Vec<u8>>,
}
#[derive(Clone)]
struct Geyser {
    connections: tokio::sync::mpsc::Sender<Connection>,
    replay_floor: Arc<AtomicU64>,
}
struct Subscribe(Geyser);
struct SubscribeReplayInfo(u64);

impl tonic::server::UnaryService<Vec<u8>> for SubscribeReplayInfo {
    type Response = Vec<u8>;
    type Future = std::future::Ready<Result<tonic::Response<Vec<u8>>, tonic::Status>>;

    fn call(&mut self, _: tonic::Request<Vec<u8>>) -> Self::Future {
        std::future::ready(if self.0 == 0 {
            Err(tonic::Status::unimplemented("replay floor unknown"))
        } else {
            Ok(tonic::Response::new(scalar(1, self.0)))
        })
    }
}

impl tonic::server::StreamingService<Vec<u8>> for Subscribe {
    type Response = Vec<u8>;
    type ResponseStream = tokio_stream::wrappers::ReceiverStream<Result<Vec<u8>, tonic::Status>>;
    type Future = Pin<
        Box<
            dyn Future<Output = Result<tonic::Response<Self::ResponseStream>, tonic::Status>>
                + Send,
        >,
    >;
    fn call(&mut self, mut req: tonic::Request<tonic::Streaming<Vec<u8>>>) -> Self::Future {
        let service = self.0.clone();
        Box::pin(async move {
            assert!(
                req.metadata().get("x-token").is_none(),
                "public source must work without token"
            );
            let session = req
                .metadata()
                .get("x-xone-session-id")
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned();
            let request =
                SubscribeRequest::decode(req.get_mut().message().await?.unwrap().as_slice())
                    .unwrap();
            let (send, recv) = tokio::sync::mpsc::channel(8);
            let (requests, client_requests) = tokio::sync::mpsc::channel(8);
            let mut inbound = req.into_inner();
            tokio::spawn(async move {
                while let Ok(Some(message)) = inbound.message().await {
                    if requests.send(message).await.is_err() {
                        break;
                    }
                }
            });
            service
                .connections
                .send(Connection {
                    session,
                    request,
                    send,
                    client_requests,
                })
                .await
                .map_err(|_| tonic::Status::unavailable("test closed"))?;
            Ok(tonic::Response::new(
                tokio_stream::wrappers::ReceiverStream::new(recv),
            ))
        })
    }
}
impl Service<http::Request<tonic::body::Body>> for Geyser {
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;
    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }
    fn call(&mut self, req: http::Request<tonic::body::Body>) -> Self::Future {
        let s = self.clone();
        Box::pin(async move {
            let mut grpc = tonic::server::Grpc::new(RawCodec);
            match req.uri().path() {
                "/geyser.Geyser/Subscribe" => Ok(grpc.streaming(Subscribe(s), req).await),
                "/geyser.Geyser/SubscribeReplayInfo" => {
                    let floor = s.replay_floor.load(Ordering::SeqCst);
                    Ok(grpc.unary(SubscribeReplayInfo(floor), req).await)
                }
                _ => Ok(tonic::Status::unimplemented("method").into_http()),
            }
        })
    }
}
impl tonic::server::NamedService for Geyser {
    const NAME: &'static str = "geyser.Geyser";
}
struct Harness {
    directory: Temp,
    cfg: ConfigSnapshot,
    catalog: AdmittedCatalog,
    accounts: BTreeMap<String, Account>,
    executable_accounts: BTreeSet<String>,
    wire_versions: BTreeMap<String, u64>,
    wire_parent_hash: Option<String>,
    connections: tokio::sync::mpsc::Receiver<Connection>,
    replay_floor: Arc<AtomicU64>,
    server: tokio::task::JoinHandle<()>,
}
impl Harness {
    async fn new() -> Self {
        let (chain, accounts) = normal_bank::archive();
        Self::with_accounts(chain, accounts, BTreeSet::new()).await
    }

    async fn with_accounts(
        chain: xone_config::Chain,
        accounts: BTreeMap<String, Account>,
        executable_accounts: BTreeSet<String>,
    ) -> Self {
        let directory = Temp::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (send, connections) = tokio::sync::mpsc::channel(8);
        let replay_floor = Arc::new(AtomicU64::new(0));
        let geyser = Geyser {
            connections: send,
            replay_floor: replay_floor.clone(),
        };
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(geyser)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener))
                .await
                .unwrap();
        });
        let mut cfg =
            xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
        cfg.config.state.path = directory.0.join("state").to_string_lossy().into();
        cfg.config.chains = vec![chain.clone()];
        cfg.config.startup.max_baseline_age_ms = 5000;
        let stream=serde_json::from_value(json!({"endpoint":format!("http://{address}"),"source_id":"public-geyser",
            "proto_commit":PROJECTION_SCHEMA_COMMIT,"allow_loopback_plaintext":true,"connect_timeout_ms":500,"idle_timeout_ms":1000,"wal_ack_timeout_ms":1000,"reconnect_delay_ms":20,
            "max_frame_bytes":1048576,"max_wal_bytes":8388608,"max_wal_records":1000,"max_replay_records":10,"max_replay_slots":4,"max_stream_bytes":8388608,"max_stream_slots":16,"max_stream_updates":1024,
            "max_manifest_bytes":1048576,"max_catalog_pools":16,"manifest_directory":directory.0.join("manifests"),"catalog_file":directory.0.join("catalog.json")})).unwrap();
        cfg.config.yellowstone.insert(chain.key.clone(), stream);
        let catalog = AdmittedCatalog {
            capture_execution_accounts: false,
            version: 1,
            revision: 1,
            chain_key: chain.key,
            genesis_hash: chain.genesis_hash,
            pools: chain.pools,
        };
        std::fs::create_dir_all(directory.0.join("manifests")).unwrap();
        write_json(&directory.0.join("catalog.json"), &catalog);
        Self {
            directory,
            cfg,
            catalog,
            accounts,
            executable_accounts,
            wire_versions: BTreeMap::new(),
            wire_parent_hash: None,
            connections,
            replay_floor,
            server,
        }
    }
    async fn connection(&mut self) -> Connection {
        tokio::time::timeout(Duration::from_secs(30), self.connections.recv())
            .await
            .unwrap()
            .unwrap()
    }
    fn manifest(&self, connection: &Connection, slot: u64) -> BankManifest {
        let parent = BankId {
            slot: slot - 1,
            bank_id: slot + 99,
        };
        let parent_accounts = self
            .accounts
            .iter()
            .map(|(id, a)| ManifestAccount {
                pubkey: id.clone(),
                owner: a.owner.clone(),
                lamports: 1,
                executable: self.executable_accounts.contains(id),
                rent_epoch: 0,
                write_slot: parent.slot,
                write_bank_id: parent.bank_id,
                write_version: slot - 99,
                data_base64: STANDARD.encode(&a.data),
                txn_signature_base64: None,
            })
            .collect::<Vec<_>>();
        let final_versions = parent_accounts
            .iter()
            .map(|a| {
                let mut update = a.account().unwrap();
                update.bank = BankId {
                    slot,
                    bank_id: slot + 100,
                };
                update.write_version = slot - 98;
                FinalVersion {
                    pubkey: a.pubkey.clone(),
                    write_version: slot - 98,
                    account_sha256: account_fingerprint(&update)
                        .iter()
                        .map(|b| format!("{b:02x}"))
                        .collect(),
                }
            })
            .collect();
        BankManifest {
            version: 1,
            chain_key: self.catalog.chain_key.clone(),
            genesis_hash: self.catalog.genesis_hash.clone(),
            source_id: "public-geyser".into(),
            session_id: connection.session.clone(),
            catalog_identity: self.catalog.identity().unwrap(),
            parent: ManifestAnchor {
                slot: slot - 1,
                bank_id: slot + 99,
                blockhash: blockhash(slot - 1),
            },
            bank: ManifestAnchor {
                slot,
                bank_id: slot + 100,
                blockhash: blockhash(slot),
            },
            timestamp_ms: xone_observability::now_ms(),
            parent_accounts,
            expected_account_updates: self.accounts.len() as u64,
            final_versions,
            skipped_slots: vec![],
            native_writes: vec![],
            native_transactions: None,
        }
    }
    fn save_manifest(&self, m: &BankManifest) {
        write_json(
            &self.directory.0.join("manifests").join(format!(
                "{}-{}-{}.json",
                m.session_id, m.bank.slot, m.bank.bank_id
            )),
            m,
        );
    }
    async fn send_block(&self, c: &Connection, slot: u64, finalize: bool) {
        self.send_block_from(c, slot, slot - 1, finalize).await;
    }
    async fn send_block_from(&self, c: &Connection, slot: u64, parent: u64, finalize: bool) {
        self.send_block_with_hash(c, slot, parent, &blockhash(slot), finalize)
            .await;
    }

    async fn send_block_with_hash(
        &self,
        c: &Connection,
        slot: u64,
        parent: u64,
        hash: &str,
        finalize: bool,
    ) {
        let mut block = [
            scalar(1, slot),
            bytes(2, hash.as_bytes()),
            scalar(7, parent),
            bytes(
                8,
                self.wire_parent_hash
                    .clone()
                    .unwrap_or_else(|| blockhash(parent))
                    .as_bytes(),
            ),
            scalar(9, 0),
            scalar(10, self.accounts.len() as u64),
            scalar(12, 0),
            scalar(14, slot + 100),
        ]
        .concat();
        for (id, a) in &self.accounts {
            block.extend(bytes(
                11,
                &[
                    bytes(1, &bs58::decode(id).into_vec().unwrap()),
                    scalar(2, 1),
                    bytes(3, &bs58::decode(&a.owner).into_vec().unwrap()),
                    scalar(4, u64::from(self.executable_accounts.contains(id))),
                    scalar(5, 0),
                    bytes(6, &a.data),
                    scalar(7, self.wire_versions.get(id).copied().unwrap_or(slot - 98)),
                ]
                .concat(),
            ));
        }
        c.send.send(Ok(bytes(5, &block))).await.unwrap();
        if finalize {
            c.send
                .send(Ok(finalized_bank(slot, parent, slot + 100)))
                .await
                .unwrap();
        }
    }
}
impl Drop for Harness {
    fn drop(&mut self) {
        self.server.abort();
    }
}
fn write_json(path: &Path, value: &impl serde::Serialize) {
    let temp = path.with_extension("tmp");
    std::fs::write(&temp, serde_json::to_vec(value).unwrap()).unwrap();
    std::fs::rename(temp, path).unwrap();
}
fn blockhash(slot: u64) -> String {
    bs58::encode([slot as u8; 32]).into_string()
}
fn varint(mut n: u64) -> Vec<u8> {
    let mut out = vec![];
    while n >= 128 {
        out.push(n as u8 | 128);
        n >>= 7;
    }
    out.push(n as u8);
    out
}
fn scalar(tag: u64, n: u64) -> Vec<u8> {
    [varint(tag << 3), varint(n)].concat()
}
fn bytes(tag: u64, value: &[u8]) -> Vec<u8> {
    [
        varint(tag << 3 | 2),
        varint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}
fn finalized(slot: u64) -> Vec<u8> {
    finalized_bank(slot, slot - 1, slot + 100)
}
fn finalized_bank(slot: u64, parent: u64, bank_id: u64) -> Vec<u8> {
    bytes(
        3,
        &[
            scalar(1, slot),
            scalar(2, parent),
            scalar(3, 2),
            scalar(5, bank_id),
        ]
        .concat(),
    )
}
async fn wait(parser: &Parser, check: impl Fn(&xone_solana_ingest::service::StreamStatus) -> bool) {
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            let s = parser.stream_status("solana:localnet").unwrap();
            if check(&s) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "last stream status: {:?}",
            parser.stream_status("solana:localnet")
        )
    });
}
struct ApiServer {
    stop: tokio::sync::oneshot::Sender<()>,
    task: tokio::task::JoinHandle<()>,
}
impl ApiServer {
    async fn close(self) {
        let _ = self.stop.send(());
        self.task.await.unwrap();
    }
}
async fn api(parser: &Parser) -> (String, ApiServer) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handler = parser.handler();
    let (stop, done) = tokio::sync::oneshot::channel();
    let task = tokio::spawn(async move {
        axum::serve(listener, handler)
            .with_graceful_shutdown(async {
                let _ = done.await;
            })
            .await
            .unwrap();
    });
    (format!("http://{address}"), ApiServer { stop, task })
}
async fn baseline(url: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{url}/internal/chains/solana:localnet/baseline"))
        .send()
        .await
        .unwrap()
}

#[tokio::test]
async fn shared_source_references_require_bearer_and_production_profile() {
    let mut harness = Harness::new().await;
    harness.cfg.token = "isolated-source-references".into();
    let parser = Parser::new(harness.cfg.clone()).unwrap();
    let (url, listener) = api(&parser).await;
    let http = reqwest::Client::new();
    let path = format!("{url}/internal/chains/solana:localnet/source-reclamation-refs");
    let unauthorized = http.get(&path).send().await.unwrap();
    assert_eq!(unauthorized.status(), reqwest::StatusCode::UNAUTHORIZED);
    let unavailable = http
        .get(path)
        .bearer_auth(&harness.cfg.token)
        .send()
        .await
        .unwrap();
    assert_eq!(
        unavailable.status(),
        reqwest::StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        unavailable.json::<Value>().await.unwrap(),
        json!({"error":"SOURCE_RECLAMATION_NOT_CONFIGURED"})
    );
    let legacy = http
        .get(format!("{url}/internal/chains/solana:localnet/source-refs"))
        .bearer_auth(&harness.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(
        legacy,
        json!({
            "chain_key": "solana:localnet", "protected_blockhashes": [], "committed_slot": 0,
            "gc_permitted": true, "ready": false,
        })
    );
    listener.close().await;
    drop(parser);

    let stream = harness.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    let mut backup = stream.primary_source();
    backup.endpoint = "http://127.0.0.1:3".into();
    backup.source_id = "backup".into();
    backup.manifest_directory = "backup-manifests".into();
    stream.failover_sources.push(backup);
    stream.shared_reclamation = true;
    let parser = Parser::new(harness.cfg.clone()).unwrap();
    let (url, api) = api(&parser).await;
    let shared = http
        .get(format!("{url}/internal/chains/solana:localnet/source-refs"))
        .bearer_auth(&harness.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(shared["gc_permitted"], json!(false));
    api.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finalized_stream_commits_raydium_and_orca_in_one_snapshot() {
    check_finalized_raydium_and_orca(None, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires XONE_LIVE_YELLOWSTONE_ROUTER pointing to the dex-router binary"]
async fn finalized_stream_quotes_raydium_and_orca_from_one_snapshot() {
    let binary = std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER")
        .expect("set XONE_LIVE_YELLOWSTONE_ROUTER to the absolute dex-router binary path");
    check_finalized_raydium_and_orca(Some(Path::new(&binary)), false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires XONE_LIVE_YELLOWSTONE_ROUTER pointing to the dex-router binary"]
async fn finalized_stream_quotes_two_hop_routes_across_raydium_and_orca() {
    let binary = std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER")
        .expect("set XONE_LIVE_YELLOWSTONE_ROUTER to the absolute dex-router binary path");
    check_finalized_raydium_and_orca(Some(Path::new(&binary)), true).await;
}

async fn check_finalized_raydium_and_orca(router_binary: Option<&Path>, two_hops: bool) {
    let raydium = live_validator::raydium_without_creator_fees();
    let mut orca = if two_hops {
        orca_support::Fixture::with_pair(false, raydium.pool.token1.clone(), orca_support::key(24))
    } else {
        let orca = orca_support::Fixture::new(false);
        assert_eq!(raydium.pool.token0, orca.pool.token0);
        assert_eq!(raydium.pool.token1, orca.pool.token1);
        orca
    };
    // Both pools use the same SPL Token program bytes in the assembled Bank.
    orca.pool
        .orca_whirlpool
        .as_mut()
        .unwrap()
        .expected_token_program_code_sha256 = raydium
        .pool
        .raydium_cpmm
        .as_ref()
        .unwrap()
        .expected_token_program_code_sha256
        .clone();
    let mut executables = BTreeSet::new();
    let mut accounts = raydium.accounts;
    for (key, account) in orca.accounts {
        accounts.entry(key).or_insert(account);
    }
    let accounts = accounts
        .into_iter()
        .map(|(key, account)| {
            if account.executable {
                executables.insert(key.clone());
            }
            (
                key,
                Account {
                    owner: account.owner,
                    data: account.data,
                },
            )
        })
        .collect();
    let raydium_id = raydium.pool.id.clone();
    let orca_id = orca.pool.id.clone();
    let mut chain = raydium.chain;
    chain.key = "solana:localnet".into();
    chain.owner_service = "chain-parser-rust".into();
    chain.pools = vec![raydium.pool, orca.pool];
    let mut harness = Harness::with_accounts(chain, accounts, executables).await;
    let chain = &harness.cfg.config.chains[0];
    let mut parser_config = harness.cfg.clone();
    if router_binary.is_some() {
        // Keep the gRPC session open while the separate Router process starts.
        parser_config
            .config
            .yellowstone
            .get_mut(&chain.key)
            .unwrap()
            .idle_timeout_ms = 45_000;
    }
    let parser = Parser::new(parser_config).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let mut router = router_binary
        .map(|binary| live_validator::Router::start(binary, &harness.directory.0, &url, chain));
    let connection = harness.connection().await;
    let timestamp = xone_observability::now_ms() / 1000;
    let clock = harness.accounts.get_mut(orca_support::CLOCK).unwrap();
    orca_support::put64(&mut clock.data, 32, timestamp);
    let mut manifest = harness.manifest(&connection, 100);
    manifest.timestamp_ms = timestamp * 1000;
    let parent_clock = manifest
        .parent_accounts
        .iter_mut()
        .find(|account| account.pubkey == orca_support::CLOCK)
        .unwrap();
    let mut data = STANDARD.decode(&parent_clock.data_base64).unwrap();
    orca_support::put64(&mut data, 0, manifest.parent.slot);
    parent_clock.data_base64 = STANDARD.encode(data);
    harness.save_manifest(&manifest);
    harness.send_block(&connection, 100, false).await;
    wait(&parser, |status| status.captured_cursor >= 1).await;
    assert!(!baseline(&url).await.status().is_success());
    connection.send.send(Ok(finalized(100))).await.unwrap();

    wait(&parser, |status| status.phase == "LIVE").await;
    let snapshot: Value = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 100);
    let pools: BTreeMap<_, _> = snapshot["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pool| {
            (
                pool["pool_id"].as_str().unwrap(),
                pool["protocol"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        pools,
        BTreeMap::from([
            (raydium_id.as_str(), "raydium-cpmm-creator"),
            (orca_id.as_str(), "orca-whirlpools-static"),
        ])
    );
    if let Some(router) = &mut router {
        let chain = harness.cfg.config.chains[0].clone();
        let reference = &snapshot["reference"];
        let options = router.quote_options(reference).await;
        let chains = options["chains"].as_array().unwrap();
        assert_eq!(chains.len(), 1);
        assert_eq!(chains[0]["chainKey"], chain.key);
        assert_eq!(chains[0]["poolCount"], 2);
        let options = chains[0]["pools"].as_array().unwrap();
        assert_eq!(options.len(), pools.len());
        let mut available_ids = BTreeSet::new();
        for pool in options {
            let pool_id = pool["poolId"].as_str().unwrap();
            assert!(
                available_ids.insert(pool_id),
                "duplicate Router pool {pool_id}"
            );
            assert_eq!(pool["protocol"], pools[pool_id]);
            assert_eq!(pool["available"], true, "{pool}");
            let directions = pool["directions"].as_array().unwrap();
            assert_eq!(directions.len(), 2);
            let configured = chain.pools.iter().find(|pool| pool.id == pool_id).unwrap();
            for (sell, buy) in [
                (&configured.token0, &configured.token1),
                (&configured.token1, &configured.token0),
            ] {
                assert!(directions.contains(&json!({
                    "sellToken": sell, "buyToken": buy, "quoteModes": ["EXACT_IN", "EXACT_OUT"]
                })));
            }
        }
        let forward = [raydium_id.as_str(), orca_id.as_str()];
        let reverse = [orca_id.as_str(), raydium_id.as_str()];
        let hops = if two_hops { 2 } else { 1 };
        let cases = if two_hops {
            &[
                (100, "1806", "53", "471", "206"),
                (101, "2258", "42", "380", "257"),
            ][..]
        } else {
            &[(100, "1816", "52", "996", "102")][..]
        };
        let sell = &chain.pools[0].token0;
        let buy = &chain.pools[1].token1;
        for &(slot, forward_in, forward_out, reverse_in, reverse_out) in cases {
            let reference = if slot == 100 {
                reference.clone()
            } else {
                let parent_accounts = harness.manifest(&connection, slot).parent_accounts;
                orca_support::put64(
                    &mut harness.accounts.get_mut(orca_support::CLOCK).unwrap().data,
                    0,
                    slot,
                );
                let vault = &chain.pools[0].accounts[2];
                orca_support::put64(
                    &mut harness.accounts.get_mut(vault).unwrap().data,
                    64,
                    25000,
                );
                let mut manifest = harness.manifest(&connection, slot);
                manifest.parent_accounts = parent_accounts;
                manifest.timestamp_ms = timestamp * 1000;
                harness.save_manifest(&manifest);
                harness.send_block(&connection, slot, true).await;
                wait(&parser, |status| {
                    status.phase == "LIVE" && status.committed_cursor == 4
                })
                .await;
                let snapshot: Value = baseline(&url)
                    .await
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                let next = &snapshot["reference"];
                assert_eq!(next["block"]["number_or_slot"], slot);
                assert_eq!(
                    next["online_generation"],
                    reference["online_generation"].as_u64().unwrap() + 1
                );
                assert_eq!(next["canonical_epoch"], reference["canonical_epoch"]);
                assert_eq!(
                    next["journal_seq"],
                    reference["journal_seq"].as_u64().unwrap() + 1
                );
                router.quote_options(next).await;
                next.clone()
            };
            let quotes = router
                .check_routes(
                    &url,
                    &chain.key,
                    Some(reference["journal_seq"].as_u64().unwrap()),
                    [
                        ExpectedRoute {
                            sell,
                            buy,
                            pools: &forward[..hops],
                            exact_in: forward_in,
                            target_buy: "100",
                            exact_out: forward_out,
                        },
                        ExpectedRoute {
                            sell: buy,
                            buy: sell,
                            pools: &reverse[..hops],
                            exact_in: reverse_in,
                            target_buy: "100",
                            exact_out: reverse_out,
                        },
                    ],
                )
                .await;
            assert_eq!(quotes.len(), 4);
            for quote in quotes {
                assert_eq!(quote["response"]["snapshotRef"], reference);
            }
        }
    }
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires XONE_LIVE_YELLOWSTONE_ROUTER pointing to the dex-router binary"]
async fn finalized_stream_quotes_raydium_clmm_after_fee_update() {
    let binary = std::env::var_os("XONE_LIVE_YELLOWSTONE_ROUTER")
        .expect("set XONE_LIVE_YELLOWSTONE_ROUTER to the absolute dex-router binary path");
    let fixture: Value = serde_json::from_str(include_str!(
        "../../../test/fixtures/solana/rayclmm-base.json"
    ))
    .unwrap();
    let pool: xone_config::PoolConfig =
        serde_json::from_value(fixture["pool_config"].clone()).unwrap();
    let (mut chain, _) = normal_bank::archive();
    chain.key = "solana:localnet".into();
    chain.owner_service = "chain-parser-rust".into();
    chain.pools = vec![pool.clone()];
    let mut executable_accounts = BTreeSet::new();
    let accounts = fixture["rpc_accounts"]
        .as_object()
        .unwrap()
        .iter()
        .map(|(id, row)| {
            if row["executable"].as_bool().unwrap() {
                executable_accounts.insert(id.clone());
            }
            (
                id.clone(),
                Account {
                    owner: row["owner"].as_str().unwrap().to_owned(),
                    data: STANDARD
                        .decode(row["data_base64"].as_str().unwrap())
                        .unwrap(),
                },
            )
        })
        .collect();
    let mut harness = Harness::with_accounts(chain.clone(), accounts, executable_accounts).await;
    harness
        .cfg
        .config
        .yellowstone
        .get_mut(&chain.key)
        .unwrap()
        .idle_timeout_ms = 45_000;
    let parser = Parser::new(harness.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let mut router =
        live_validator::Router::start(Path::new(&binary), &harness.directory.0, &url, &chain);
    let connection = harness.connection().await;
    let first_slot = fixture["metadata"]["bank_slot"].as_u64().unwrap();
    let clock = orca_support::CLOCK;
    let timestamp = xone_observability::now_ms() / 1000;
    orca_support::put64(&mut harness.accounts.get_mut(clock).unwrap().data, 32, timestamp);
    let mut first = harness.manifest(&connection, first_slot);
    first.timestamp_ms = timestamp * 1000;
    let parent_clock = first
        .parent_accounts
        .iter_mut()
        .find(|row| row.pubkey == clock)
        .unwrap();
    let mut data = STANDARD.decode(&parent_clock.data_base64).unwrap();
    orca_support::put64(&mut data, 0, first_slot - 1);
    parent_clock.data_base64 = STANDARD.encode(data);
    harness.save_manifest(&first);
    harness.send_block(&connection, first_slot, false).await;
    wait(&parser, |status| status.captured_cursor >= 1).await;
    assert!(!baseline(&url).await.status().is_success());
    connection
        .send
        .send(Ok(finalized(first_slot)))
        .await
        .unwrap();
    wait(&parser, |status| {
        status.phase == "LIVE" && status.committed_cursor == 2
    })
    .await;

    let mut previous: Option<Value> = None;
    let path = [pool.id.as_str()];
    // Original Raydium fixtures cover input 1000 and output target 17 at both fees.
    for (slot, fee, forward_in, forward_out, reverse_in, reverse_out) in [
        (first_slot, 2500, "997", "18", "996", "19"),
        (first_slot + 1, 0, "1001", "17", "999", "18"),
    ] {
        if slot != first_slot {
            let parent = harness.manifest(&connection, slot).parent_accounts;
            orca_support::put64(&mut harness.accounts.get_mut(clock).unwrap().data, 0, slot);
            let config = &mut harness.accounts.get_mut(&pool.accounts[3]).unwrap().data;
            // AmmConfig protocol, trade and fund fee fields.
            for offset in [43, 47, 53] {
                config[offset..offset + 4].copy_from_slice(&0u32.to_le_bytes());
            }
            let mut manifest = harness.manifest(&connection, slot);
            manifest.parent_accounts = parent;
            manifest.timestamp_ms = timestamp * 1000;
            harness.save_manifest(&manifest);
            harness.send_block(&connection, slot, true).await;
            wait(&parser, |status| {
                status.phase == "LIVE" && status.committed_cursor == 4
            })
            .await;
        }
        let snapshot: Value = baseline(&url)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let reference = &snapshot["reference"];
        assert_eq!(reference["block"]["number_or_slot"], slot);
        if let Some(previous) = &previous {
            assert_eq!(reference["canonical_epoch"], previous["canonical_epoch"]);
            for field in ["online_generation", "journal_seq"] {
                assert_eq!(reference[field], previous[field].as_u64().unwrap() + 1);
            }
        }
        assert_eq!(snapshot["pools"].as_array().unwrap().len(), 1);
        assert_eq!(snapshot["pools"][0]["pool_id"], pool.id);
        assert_eq!(snapshot["pools"][0]["raydium_clmm"]["bank_slot"], slot);
        assert_eq!(snapshot["pools"][0]["raydium_clmm"]["trade_fee_rate"], fee);
        let options = router.quote_options(reference).await;
        assert_eq!(options["chains"][0]["pools"][0]["available"], true);
        let quotes = router
            .check_routes(
                &url,
                &chain.key,
                reference["journal_seq"].as_u64(),
                [
                    ExpectedRoute {
                        sell: &pool.token0,
                        buy: &pool.token1,
                        pools: &path,
                        exact_in: forward_in,
                        target_buy: "17",
                        exact_out: forward_out,
                    },
                    ExpectedRoute {
                        sell: &pool.token1,
                        buy: &pool.token0,
                        pools: &path,
                        exact_in: reverse_in,
                        target_buy: "17",
                        exact_out: reverse_out,
                    },
                ],
            )
            .await;
        assert_eq!(quotes.len(), 4);
        for quote in quotes {
            assert_eq!(&quote["response"]["snapshotRef"], reference);
        }
        previous = Some(reference.clone());
    }
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_public_grpc_publishes_only_complete_bank_then_revokes_and_restarts_head_first() {
    let mut h = Harness::new().await;
    // Keep this session alive during slow manifest and baseline work. The
    // session identity assertions below rely on an explicit EOF for reconnect.
    let stream = h
        .cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap();
    stream.connect_timeout_ms = 5_000;
    stream.idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    assert_eq!(c.request.from_slot, None);
    assert!(c.request.blocks["full-block"].account_include.is_empty());
    let m = h.manifest(&c, 100);
    h.save_manifest(&m);
    h.send_block(&c, 100, false).await;
    wait(&parser, |s| s.captured_cursor >= 1).await;
    assert!(
        !baseline(&url).await.status().is_success(),
        "block counts do not prove finalized bank"
    );
    c.send.send(Ok(finalized(100))).await.unwrap();
    wait(&parser, |s| s.phase == "LIVE").await;
    let first: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(first["reference"]["block"]["number_or_slot"], 100);
    assert_eq!(first["pools"].as_array().unwrap().len(), 1);
    assert!(
        first["history_gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["from"] == 1
                && g["to"] == 99
                && g["reason"] == "HEAD_FIRST_CURRENT_BANK_BASELINE"),
        "cold HEAD_FIRST must not imply complete pre-baseline history: {first}"
    );
    let evidence: xone_solana_ingest::service::StreamEvidence =
        serde_json::from_str(first["source"].as_str().unwrap()).unwrap();
    assert_eq!(evidence.wal_cursor, 2);
    assert_eq!(evidence.session_id, c.session);
    assert_eq!(evidence.catalog_identity, h.catalog.identity().unwrap());
    let account = &m.parent_accounts[0];
    let proof_url = format!("{url}/internal/chains/solana:localnet/execution-bank");
    let proof_request = |blockhash: &str| {
        reqwest::Client::new().get(&proof_url).query(&[
            ("slot", "100"),
            ("blockhash", blockhash),
            ("keys", &account.pubkey),
        ])
    };
    let proof: Value = proof_request(&m.bank.blockhash)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(proof["snapshotRef"], first["reference"]);
    assert_eq!(proof["source"], serde_json::to_value(&evidence).unwrap());
    let digest = xone_domain::hash(&(
        &account.owner,
        account.lamports,
        account.executable,
        account.rent_epoch,
        &account.data_base64,
    ))
    .unwrap();
    assert_eq!(
        proof["accounts"],
        json!({&account.pubkey:{
            "writeSlot":100,"writeBankId":200,"writeVersion":2,"accountSha256":digest,
        }})
    );
    assert!(!proof_request(&m.parent.blockhash)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    let unit = xone_kafka_transport::Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: serde_json::from_value(first.clone()).unwrap(),
        normalized_facts: None,
    };
    let wire = xone_kafka_transport::encode_unit(&unit).unwrap();
    assert_eq!(
        xone_kafka_transport::decode_unit(&wire)
            .unwrap()
            .snapshot
            .source,
        unit.snapshot.source
    );
    assert_eq!(
        parser
            .stream_status("solana:localnet")
            .unwrap()
            .committed_cursor,
        2
    );
    let old_session = c.session.clone();
    drop(c);
    let c2 = h.connection().await;
    assert_ne!(c2.session, old_session);
    assert_eq!(c2.request.from_slot, Some(101));
    let journal: Value = reqwest::Client::new()
        .get(format!(
            "{url}/internal/chains/solana:localnet/journal?after=0"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        journal
            .as_array()
            .unwrap()
            .iter()
            .any(|record| record["kind"] == "ONLINE_SCOPE_REVOKED"),
        "EOF must revoke through the actual normal owner journal: {journal}"
    );
    assert!(
        !baseline(&url).await.status().is_success(),
        "EOF revokes normal owner state"
    );
    assert!(!proof_request(&m.bank.blockhash)
        .send()
        .await
        .unwrap()
        .status()
        .is_success());
    // The short replay request cannot cover the actual new head: reconnect must
    // explicitly discard it and acquire HEAD_FIRST rather than replay unbounded.
    c2.send.send(Ok(finalized(120))).await.unwrap();
    let c3 = h.connection().await;
    assert_eq!(c3.request.from_slot, None);
    let m = h.manifest(&c3, 120);
    h.save_manifest(&m);
    h.send_block(&c3, 120, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let second: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(
        second["history_gaps"],
        json!([
            {"from": 1, "to": 99, "reason": "HEAD_FIRST_CURRENT_BANK_BASELINE"},
            {"from": 101, "to": 119, "reason": "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN"}
        ])
    );
    let generation = second["reference"]["online_generation"].as_u64().unwrap();
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c3);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c4 = h.connection().await;
    assert_eq!(c4.request.from_slot, None);
    assert_ne!(c4.session, old_session);
    let (url, http) = api(&parser).await;
    assert!(!baseline(&url).await.status().is_success());
    let m = h.manifest(&c4, 130);
    h.save_manifest(&m);
    h.send_block(&c4, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let third: Value = baseline(&url).await.json().await.unwrap();
    assert!(third["reference"]["online_generation"].as_u64().unwrap() > generation);
    assert_eq!(
        third["history_gaps"],
        json!([
            {"from": 1, "to": 99, "reason": "HEAD_FIRST_CURRENT_BANK_BASELINE"},
            {"from": 101, "to": 119, "reason": "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN"},
            {"from": 121, "to": 129, "reason": "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN"}
        ])
    );
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c4);
    let wal = FrameWal::open(
        &h.directory.0.join("state/yellowstone/solana-localnet"),
        "solana:localnet",
        FrameWalLimits {
            max_frame_bytes: 1048576,
            max_total_bytes: 8388608,
            max_records: 1000,
        },
    )
    .unwrap();
    assert_eq!(wal.recovery_cursor().sequence, 7);
    assert_eq!(wal.read(1).unwrap().frame.source.session_id, old_session);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_raw_ack_survives_unsupported_frame_and_missing_or_cross_session_bank_proof() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    c.send.send(Ok(vec![255, 0, 128])).await.unwrap();
    let c2 = h.connection().await;
    assert_ne!(c.session, c2.session);
    assert!(!baseline(&url).await.status().is_success());
    h.send_block(&c2, 100, true).await;
    wait(&parser, |s| s.captured_cursor >= 3).await;
    let mut m = h.manifest(&c2, 101);
    m.session_id = c.session.clone();
    let path = h
        .directory
        .0
        .join("manifests")
        .join(format!("{}-101-201.json", c2.session));
    write_json(&path, &m);
    h.send_block(&c2, 101, true).await;
    let c3 = h.connection().await;
    assert_ne!(c2.session, c3.session);
    assert!(!baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
    drop(c2);
    drop(c3);
    let wal = FrameWal::open(
        &h.directory.0.join("state/yellowstone/solana-localnet"),
        "solana:localnet",
        FrameWalLimits {
            max_frame_bytes: 1048576,
            max_total_bytes: 8388608,
            max_records: 1000,
        },
    )
    .unwrap();
    assert_eq!(wal.read(1).unwrap().frame.protobuf, vec![255, 0, 128]);
    assert_eq!(wal.recovery_cursor(), WalCursor::start());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn catalog_change_before_first_frame_restarts_native_registration() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let first = h.connection().await;

    h.catalog.revision += 1;
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    first.send.send(Ok(bytes(6, &[]))).await.unwrap();
    wait(&parser, |status| {
        status.last_error == "STREAM_ADMITTED_CATALOG_CHANGED"
    })
    .await;

    let next = h.connection().await;
    assert_ne!(first.session, next.session);
    let manifests = h.directory.0.join("manifests");
    assert!(!manifests
        .join(format!("{}.request", first.session))
        .exists());
    let request: Value = serde_json::from_slice(
        &std::fs::read(manifests.join(format!("{}.request", next.session))).unwrap(),
    )
    .unwrap();
    assert_eq!(request["catalog_identity"], h.catalog.identity().unwrap());
    assert_eq!(request["catalog_revision"], h.catalog.revision);

    h.save_manifest(&h.manifest(&next, 100));
    h.send_block(&next, 100, true).await;
    wait(&parser, |status| status.phase == "LIVE").await;
    parser.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn current_admitted_catalog_expands_normal_scope_without_startup_yaml_pool() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    let m = h.manifest(&c, 100);
    h.save_manifest(&m);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let before: Value = baseline(&url).await.json().await.unwrap();
    let generation = before["reference"]["online_generation"].as_u64().unwrap();
    let mut pool = h.catalog.pools[0].clone();
    let id = bs58::encode([42u8; 32]).into_string();
    let old = pool.id.clone();
    pool.id = id.clone();
    pool.accounts[0] = id.clone();
    let account = &h.accounts[&old];
    h.accounts.insert(
        id.clone(),
        Account {
            owner: account.owner.clone(),
            data: account.data.clone(),
        },
    );
    h.catalog.revision = 2;
    h.catalog.pools.push(pool);
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    assert!(
        !baseline(&url).await.status().is_success(),
        "catalog mutation immediately fences old scope"
    );
    let response = reqwest::Client::new()
        .post(format!(
            "{url}/internal/chains/solana:localnet/ensure-pool-scope"
        ))
        .json(&json!({"pool_ids":[id],"expected_online_generation":generation}))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 503);
    let body: Value = response.json().await.unwrap();
    assert_eq!(
        body["error"], "POOL_SCOPE_STREAM_RECOVERY_PENDING",
        "new current admission must not be rejected against startup YAML: {body}"
    );
    c.send.send(Ok(bytes(6, &[]))).await.unwrap();
    let c2 = h.connection().await;
    let m = h.manifest(&c2, 101);
    h.save_manifest(&m);
    h.send_block(&c2, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["pools"].as_array().unwrap().len(), 2);
    let response=reqwest::Client::new().post(format!("{url}/internal/chains/solana:localnet/ensure-pool-scope")).json(&json!({"pool_ids":[id],"expected_online_generation":after["reference"]["online_generation"]})).send().await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(
        response.json::<Value>().await.unwrap()["strict_historical_bank_proof"],
        true
    );
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
    drop(c2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn independent_manifest_version_dependency_digest_and_freshness_are_required() {
    for mutation in ["version", "dependency", "digest", "freshness"] {
        let mut h = Harness::new().await;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let (url, http) = api(&parser).await;
        let c = h.connection().await;
        let mut m = h.manifest(&c, 100);
        match mutation {
            "version" => m.version = 2,
            "dependency" => {
                m.final_versions.pop();
            }
            "digest" => m.final_versions[0].account_sha256 = "00".repeat(32),
            "freshness" => m.timestamp_ms = 1,
            _ => unreachable!(),
        }
        h.save_manifest(&m);
        h.send_block(&c, 100, true).await;
        let c2 = h.connection().await;
        assert!(!baseline(&url).await.status().is_success(), "{mutation}");
        parser.close().await;
        http.close().await;
        drop(parser);
        drop(c);
        drop(c2);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn strict_finalized_rpc_witness_gates_publication_and_cold_recovery() {
    let mut h = Harness::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let witness_url = format!("http://{}", listener.local_addr().unwrap());
    let witness_config = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    witness_config.finalized_witness_rpc_urls = vec![witness_config.endpoint.clone()];
    assert!(witness_config.validate().is_err());
    witness_config.finalized_witness_rpc_urls = vec![witness_url.clone()];
    witness_config.validate().unwrap();

    let expected_genesis = h.catalog.genesis_hash.clone();
    let wrong_parent_slot = Arc::new(AtomicU64::new(0));
    let reported_parent = wrong_parent_slot.clone();
    let handler = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let genesis = expected_genesis.clone();
            let reported_parent = reported_parent.load(Ordering::Relaxed);
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "getGenesisHash" => json!(genesis),
                    "getSlot" => {
                        assert_eq!(request["params"][0]["commitment"], "finalized");
                        json!(101)
                    }
                    "getBlock" => {
                        let slot = request["params"][0].as_u64().unwrap();
                        assert_eq!(request["params"][1]["commitment"], "finalized");
                        assert_eq!(request["params"][1]["transactionDetails"], "none");
                        // Only the parent slot disagrees. Checking hashes alone is insufficient.
                        json!({"blockhash":blockhash(slot),"previousBlockhash":blockhash(slot-1),
                            "parentSlot":if reported_parent == 0 { slot-1 } else { reported_parent }})
                    }
                    _ => panic!("unexpected witness RPC request {request}"),
                };
                axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }
        }),
    );
    let witness_server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });

    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(100)).await;
    let snapshot: Value = baseline(&url).await.error_for_status().unwrap().json().await.unwrap();
    let source: Value = serde_json::from_str(snapshot["source"].as_str().unwrap()).unwrap();
    assert_eq!(source["finalized_witness"], json!({
        "source_sha256":hex::encode(Sha256::digest(witness_url.as_bytes())),
        "slot":100,"blockhash":blockhash(100),"parent_slot":99,"previous_blockhash":blockhash(99),
    }));
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(first);

    wrong_parent_slot.store(99, Ordering::Relaxed);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let conflicting = h.connection().await;
    h.save_manifest(&h.manifest(&conflicting, 101));
    h.send_block(&conflicting, 101, true).await;
    wait(&parser, |s| s.last_error == "STREAM_FINALIZED_WITNESS_CONFLICT").await;
    assert!(!baseline(&url).await.status().is_success());

    wrong_parent_slot.store(0, Ordering::Relaxed);
    let recovered = h.connection().await;
    h.save_manifest(&h.manifest(&recovered, 101));
    h.send_block(&recovered, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
    witness_server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cpmm_discovery_admits_only_after_native_proof_and_a_new_owner_bank() {
    const CANDIDATE: &str = "ETCqv19UewamQUe6BAvLkiYjVXAPU5bC46vfrHZqu3Pk";
    let vaults = ["EjbYv4tfs5d9TvauB4hATY8tLD2iH7bcrXG3MMkhuaTs", "DQke2AHLmt9eDchGQaAeeLbQRHNx7GN4r5UMjCNfuoHJ"];
    let mut fixture = raydium_fixture::Fixture::new();
    fixture.chain.key = "solana:localnet".into();
    fixture.chain.owner_service = "chain-parser-rust".into();
    let mut candidate = fixture.accounts[&fixture.pool.id].clone();
    for (offset, address) in [(72, vaults[0]), (104, vaults[1]),
        (136, "3RDYwd9LdDxUqyQBWppg8j5kaywGtvUoTwqtY1wJDwBj"), (296, "HGzWBgKhaouoJ28ctpmM36JX9m38q4Ff6xuy4wfjYHnS")]
    {
        raydium_fixture::put_key(&mut candidate.data, offset, address);
    }
    fixture.accounts.insert(CANDIDATE.into(), candidate.clone());
    for (address, original) in vaults.into_iter().zip(&fixture.pool.accounts[1..3]) {
        fixture.accounts.insert(address.into(), fixture.accounts[original].clone());
    }
    let timestamp = xone_observability::now_ms() / 1000;
    raydium_fixture::put_u64(&mut fixture.accounts.get_mut(raydium_fixture::CLOCK).unwrap().data, 32, timestamp);
    let executable = fixture.accounts.iter().filter(|(_, account)| account.executable)
        .map(|(id, _)| id.clone()).collect();
    let accounts = fixture.accounts.into_iter().map(|(id, account)| (id, Account { owner: account.owner, data: account.data })).collect();
    let mut h = Harness::with_accounts(fixture.chain, accounts, executable).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let witness_url = format!("http://{}", listener.local_addr().unwrap());
    let genesis = h.catalog.genesis_hash.clone();
    let handler = axum::Router::new().route("/", axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
        let genesis = genesis.clone();
        let candidate = candidate.clone();
        async move {
            let result = match request["method"].as_str().unwrap() {
                "getAccountInfo" => {
                    assert_eq!(request["params"][0], CANDIDATE);
                    assert_eq!(request["params"][1]["minContextSlot"], 100);
                    json!({"context":{"slot":101},"value":{"owner":candidate.owner,"executable":false,
                        "lamports":candidate.lamports,"data":[STANDARD.encode(candidate.data),"base64"]}})
                }
                "getGenesisHash" => json!(genesis),
                "getSlot" => json!(102),
                "getBlock" => {
                    let slot = request["params"][0].as_u64().unwrap();
                    json!({"blockhash":blockhash(slot),"previousBlockhash":blockhash(slot-1),"parentSlot":slot-1})
                }
                _ => panic!("unexpected witness RPC request {request}"),
            };
            axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
        }
    }));
    let witness_server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    // All three fixture Banks and their Clock use the same fixed timestamp.
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    let stream = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    stream.idle_timeout_ms = 5_000;
    stream.finalized_witness_rpc_urls = vec![witness_url];
    stream.catalog_discovery = Some(xone_config::SolanaCatalogDiscovery {
        template_pool_id: fixture.pool.id,
        token_pairs: vec![[fixture.pool.token0, fixture.pool.token1]],
        templates: vec![],
        interval_ms: 1_000,
        max_dynamic_pools: 1,
    });
    h.cfg.token = "test-discovery-evidence".into();

    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let client = reqwest::Client::new();
    let token = h.cfg.token.clone();
    let baseline_url = format!("{url}/internal/chains/solana:localnet/baseline");
    let first_url = format!("{url}/internal/chains/solana:localnet/discovery-evidence/{CANDIDATE}/first");
    let read_baseline = || client.get(&baseline_url).bearer_auth(&token).send();
    assert_eq!(client.get(&first_url).bearer_auth(&token).send().await.unwrap().status(), 404);
    let publish_manifest = |h: &mut Harness, first: &Connection, slot: u64, request: &Value| {
        raydium_fixture::put_u64(&mut h.accounts.get_mut(raydium_fixture::CLOCK).unwrap().data, 0, slot);
        let mut manifest = h.manifest(first, slot);
        manifest.version = 2;
        manifest.session_id = request["session_id"].as_str().unwrap().into();
        manifest.catalog_identity = request["catalog_identity"].as_str().unwrap().into();
        manifest.timestamp_ms = timestamp * 1000;
        manifest.native_writes = manifest.parent_accounts.iter().cloned().map(|mut account| {
            account.write_slot = manifest.bank.slot;
            account.write_bank_id = manifest.bank.bank_id;
            account.write_version += 1;
            account
        }).collect();
        let parent_clock = manifest
            .parent_accounts
            .iter_mut()
            .find(|account| account.pubkey == raydium_fixture::CLOCK)
            .unwrap();
        let mut data = STANDARD.decode(&parent_clock.data_base64).unwrap();
        raydium_fixture::put_u64(&mut data, 0, manifest.parent.slot);
        parent_clock.data_base64 = STANDARD.encode(data);
        h.save_manifest(&manifest);
    };
    let native = h.directory.0.join("manifests");
    let request = |session: &str| -> Value {
        serde_json::from_slice(&std::fs::read(native.join(format!("{session}.request"))).unwrap()).unwrap()
    };
    let initial = h.connection().await;
    publish_manifest(&mut h, &initial, 100, &request(&initial.session));
    h.send_block(&initial, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let before: Value = read_baseline().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(before["pools"].as_array().unwrap().len(), 1);
    let scout_request: Value = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            if let Some(path) = std::fs::read_dir(&native).unwrap().flatten().map(|entry| entry.path()).find(|p| {
                p.extension().is_some_and(|extension| extension == "request") && p.file_name().unwrap().to_string_lossy().starts_with("scout-")
            }) {
                break serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    publish_manifest(&mut h, &initial, 101, &scout_request);
    let first_export = tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let response = client.get(&first_url).bearer_auth(&token).send().await.unwrap();
            if response.status().is_success() {
                break response.bytes().await.unwrap();
            }
            assert_eq!(response.status(), 404);
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap();
    let scout_id = scout_request["session_id"].as_str().unwrap();
    let scout_manifest = std::fs::read_dir(&native).unwrap().flatten().map(|entry| entry.path()).find(|path| {
        path.file_name().unwrap().to_string_lossy().starts_with(&format!("{scout_id}-101-"))
            && path.extension().is_some_and(|ext| ext == "json")
    }).unwrap();
    let original_bytes = std::fs::read(&scout_manifest).unwrap();
    std::fs::remove_file(&scout_manifest).unwrap();
    assert_eq!(client.get(&first_url).send().await.unwrap().status(), 401);
    let retained_bytes = client.get(&first_url).bearer_auth(&token).send().await.unwrap()
        .error_for_status().unwrap().bytes().await.unwrap();
    assert_eq!(retained_bytes, first_export);
    let retained: Value = serde_json::from_slice(&retained_bytes).unwrap();
    assert_eq!(retained["evidence"]["finalized"]["slot"], 101);
    assert_eq!(retained["evidence"]["session_id"], scout_id);
    assert_eq!(STANDARD.decode(retained["native_manifest_base64"].as_str().unwrap()).unwrap(), original_bytes);
    let exported = h.directory.0.join("discovery-first.json");
    std::fs::write(&exported, &retained_bytes).unwrap();
    let mut stricter = h.cfg.clone();
    stricter.config.yellowstone.get_mut("solana:localnet").unwrap().require_native_receipt_details_witness = true;
    let checksum = hex::encode(Sha256::digest(&retained_bytes));
    let revalidated = xone_solana_ingest::verify_discovery_export(&stricter, "solana:localnet", &exported, &checksum).unwrap();
    let revalidated: Value = serde_json::from_str(&revalidated).unwrap();
    assert_eq!(revalidated["snapshot"]["pools"][0]["pool_id"], CANDIDATE);
    assert!(xone_solana_ingest::verify_discovery_export(&stricter, "solana:localnet", &exported, &"0".repeat(64)).is_err());
    initial.send.send(Ok(bytes(6, &[]))).await.unwrap();
    let expanded = h.connection().await;
    assert_eq!(expanded.request.from_slot, Some(101));
    let expanded_request = request(&expanded.session);
    assert!(expanded_request["scope_accounts"].as_array().unwrap().contains(&json!(CANDIDATE)));
    wait(&parser, |status| {
        status.phase == "LIVE"
            && status.session_id == initial.session
            && status.pending_scope_session.as_deref() == Some(expanded.session.as_str())
    }).await;
    let serving: Value = read_baseline().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(serving["reference"], before["reference"]);
    assert_eq!(serving["pools"], before["pools"]);
    publish_manifest(&mut h, &expanded, 101, &expanded_request);
    h.send_block(&expanded, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    let handoff: Value = read_baseline().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    // The discovery Bank proves the candidate's identity. Only a later Bank
    // can publish the candidate in the current owner scope.
    assert_eq!(handoff["pools"].as_array().unwrap().len(), 1);
    assert_eq!(handoff["pools"][0]["pool_id"], before["pools"][0]["pool_id"]);
    publish_manifest(&mut h, &expanded, 102, &expanded_request);
    h.send_block(&expanded, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(102)).await;
    let after: Value = read_baseline().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(after["pools"].as_array().unwrap().len(), 2);
    assert!(after["pools"].as_array().unwrap().iter().any(|pool| pool["pool_id"] == CANDIDATE));
    parser.close().await;
    http.close().await;
    witness_server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_required_live_transaction_witness_cannot_be_replaced_by_an_account_manifest() {
    let mut h = Harness::new().await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .require_native_transaction_witness = true;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    let legacy = h.manifest(&first, 100);
    h.save_manifest(&legacy);
    h.send_block(&first, 100, true).await;

    let next = h.connection().await;
    assert!(!baseline(&url).await.status().is_success());
    let legacy_path = h.directory.0.join("manifests").join(format!(
        "{}-{}-{}.json", first.session, legacy.bank.slot, legacy.bank.bank_id
    ));
    let offline = BankManifest::load(
        &legacy_path,
        &h.cfg.config.yellowstone["solana:localnet"],
        &h.cfg.config.chains[0],
        &h.catalog,
        &SourceSession {
            source_id: legacy.source_id.clone(),
            session_id: first.session.clone(),
        },
        &legacy.bank.anchor().bank,
    )
    .unwrap();
    assert!(offline.manifest.native_transactions.is_none());

    let mut witnessed = h.manifest(&next, 100);
    witnessed.version = 3;
    witnessed.native_writes = witnessed
        .parent_accounts
        .iter()
        .cloned()
        .map(|mut record| {
            record.write_slot = witnessed.bank.slot;
            record.write_bank_id = witnessed.bank.bank_id;
            record.write_version += 1;
            record
        })
        .collect();
    witnessed.native_transactions = Some(xone_bank_source::NativeTransactionWitness {
        transaction_count: 0,
        ordered_signatures_sha256: xone_bank_source::ordered_transaction_digest(
            witnessed.bank.slot,
            witnessed.bank.bank_id,
            &witnessed.bank.blockhash,
            0,
            [],
        ),
        ordered_receipts_sha256: None,
        ordered_receipt_details_sha256: None,
    });
    h.save_manifest(&witnessed);
    h.send_block(&next, 100, true).await;
    wait(&parser, |status| status.phase == "LIVE").await;
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
}

#[test]
fn concrete_manifest_source_recovers_through_durable_scope_controller_without_online_ready_claim() {
    use std::sync::Arc;
    use xone_solana_ingest::{manifest_recovery::ManifestRecoverySource, scope::*};
    let directory = Temp::new();
    let (chain, rows) = normal_bank::archive();
    const NOW: u64 = 1_000_000;
    let now = NOW;
    let accounts = rows
        .iter()
        .map(|(id, a)| {
            let key = key(id).unwrap();
            (
                key,
                Arc::new(AccountUpdate {
                    bank: BankId {
                        slot: 100,
                        bank_id: 200,
                    },
                    pubkey: key,
                    owner: key_of(&a.owner),
                    lamports: 1,
                    executable: false,
                    rent_epoch: 0,
                    write_version: 2,
                    is_startup: false,
                    txn_signature: None,
                    data: a.data.clone(),
                }),
            )
        })
        .collect();
    let bank = CommittedBank {
        bank: BankId {
            slot: 100,
            bank_id: 200,
        },
        blockhash: blockhash(100),
        block_height: None,
        block_time: Some((NOW / 1000) as i64),
        parent: BankAnchor {
            bank: BankId {
                slot: 99,
                bank_id: 199,
            },
            blockhash: blockhash(99),
        },
        accounts,
        account_versions: BTreeMap::new(),
        transactions: BTreeMap::new(),
    };
    assert_eq!(
        xone_solana_ingest::rpc::snapshot_from_bank(&chain, &bank, now + 1000)
            .unwrap_err()
            .0,
        "BANK_BLOCK_TIME_MISMATCH"
    );
    let wal = FrameWal::open(
        &directory.0.join("wal"),
        &chain.key,
        FrameWalLimits {
            max_frame_bytes: 1024,
            max_total_bytes: 10000,
            max_records: 10,
        },
    )
    .unwrap();
    drop(wal);
    let mut wal = FrameWal::open(
        &directory.0.join("wal"),
        &chain.key,
        FrameWalLimits {
            max_frame_bytes: 1024,
            max_total_bytes: 10000,
            max_records: 10,
        },
    )
    .unwrap();
    let cursor = wal
        .capture(RawFrame {
            source: SourceSession {
                source_id: "public-geyser".into(),
                session_id: "test-source-session".into(),
            },
            sequence: 1,
            receive_timestamp_ms: now,
            protobuf: bytes(6, &[]),
        })
        .unwrap();
    let receipt = wal.read(cursor.sequence).unwrap();
    let mut source =
        ManifestRecoverySource::from_committed(&chain, &bank, now, &receipt, 100000, 2).unwrap();
    source.verify_complete(&chain).unwrap();
    let fence = Fence {
        chain_key: chain.key.clone(),
        chain_identity: chain.genesis_hash.clone(),
        owner: chain.owner_service.clone(),
        assignment: 1,
        generation: 1,
        canonical_epoch: 1,
        writer_epoch: 1,
        adapter_version: "fixture-pinned-adapter".into(),
        schema_version: "1".into(),
    };
    let budget = ScopeLimits {
        max_jobs: 2,
        max_account_bytes: 100000,
        max_tail_events: 16,
        max_tail_bytes: 100000,
        max_tail_age_ms: 5000,
        max_baseline_age_ms: 5000,
        shard_accounts: 2,
    };
    let dependencies = bank
        .accounts
        .keys()
        .map(|id| ScopeDependency {
            id: bs58::encode(id).into_string(),
            max_bytes: 10000,
        })
        .collect::<Vec<_>>();
    let store = Arc::new(
        FileScopeStore::open(
            &directory.0.join("scope"),
            fence.clone(),
            FileScopeLimits {
                max_jobs: 2,
                max_account_bytes: 100000,
                max_retained_jobs: 4,
                max_snapshot_bytes: 1_000_000,
                attempt_lease_ms: 1000,
                max_authority_lease_ms: 5000,
            },
            Arc::new(|| NOW),
        )
        .unwrap(),
    );
    let cancel = Cancellation::new();
    store.authorize(&cancel, fence.clone(), now + 4000).unwrap();
    let controller = ScopeController::new(
        ScopeConfig {
            fence: fence.clone(),
            limits: budget.clone(),
            catalog: BTreeMap::from([(chain.pools[0].id.clone(), dependencies)]),
            trusted_sources: vec!["public-geyser".into()],
        },
        store.clone(),
        || NOW,
    )
    .unwrap();
    let job = controller
        .ensure_pool_scope(
            &cancel,
            EnsurePoolScopeRequest {
                fence,
                anchor: ScopeAnchor {
                    height: 100,
                    hash: blockhash(100),
                    timestamp_ms: now,
                    cursor: receipt.cursor.sequence,
                },
                pool_ids: vec![chain.pools[0].id.clone()],
                budget,
                history_after: 0,
            },
        )
        .unwrap();
    controller.recover(&cancel, &job.id, &mut source).unwrap();
    assert_eq!(store.job(&job.id).unwrap().phase, ScopePhase::ScopedReady);
    assert_eq!(store.recovery_data(&job.id).unwrap().accounts.len(), 6);
    assert_eq!(store.readiness_scope(), "RECOVERY_DATA_ONLY");
    store.close().unwrap();
    let mut invalid = receipt.clone();
    invalid.cursor = WalCursor::start();
    assert!(
        ManifestRecoverySource::from_committed(&chain, &bank, now, &invalid, 100000, 2).is_err(),
        "a zero cursor is not a durable recovery input"
    );
}
fn key_of(value: &str) -> Pubkey {
    key(value).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn public_geyser_ping_is_durable_before_keepalive_request_and_grants_no_readiness() {
    let mut h = Harness::new().await;
    let stream = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    stream.idle_timeout_ms = 5_000;
    stream.wal_ack_timeout_ms = 3_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let mut c = h.connection().await;
    c.send.send(Ok(bytes(6, &[]))).await.unwrap();
    let response = tokio::time::timeout(Duration::from_secs(3), c.client_requests.recv()).await;
    assert!(
        response.is_ok(),
        "normal public Geyser subscription must answer server ping"
    );
    assert_eq!(response.unwrap().unwrap(), vec![0x4a, 0x02, 0x08, 0x01]);
    let status = parser.stream_status("solana:localnet").unwrap();
    assert!(status.captured_cursor >= 1);
    assert_ne!(status.phase, "LIVE");
    parser.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn single_source_heartbeats_cannot_hold_a_stalled_replay_session() {
    let mut h = Harness::new().await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .max_replay_records = 100;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(100)).await;

    let pulse = |connection: Connection| {
        tokio::spawn(async move {
            while connection.send.send(Ok(bytes(9, &[8, 1]))).await.is_ok() {
                tokio::time::sleep(Duration::from_millis(30)).await;
            }
        })
    };
    let first_pulse = pulse(first);
    let replay = h.connection().await;
    first_pulse.abort();
    assert_eq!(replay.request.from_slot, Some(101));
    let status = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(status.last_error, "STREAM_BANK_PROGRESS_DEADLINE");
    assert_eq!(status.received_bank_slot, None);
    assert_eq!(status.complete_bank_slot, None);
    assert_eq!(status.published_bank_slot, Some(100));
    assert!(!baseline(&url).await.status().is_success());

    let replay_pulse = pulse(replay);
    let head = h.connection().await;
    replay_pulse.abort();
    assert_eq!(head.request.from_slot, None);
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&head, 102));
    h.send_block(&head, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(102)).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["history_gaps"][1]["from"], 101);
    assert_eq!(snapshot["history_gaps"][1]["to"], 101);
    assert_eq!(snapshot["history_gaps"][1]["reason"], "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN");
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_higher_finalized_incomplete_bank_revokes_previous_scope_until_completion() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    let m = h.manifest(&c, 100);
    h.save_manifest(&m);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let m = h.manifest(&c, 101);
    h.save_manifest(&m);
    c.send.send(Ok(finalized(101))).await.unwrap();
    wait(&parser, |s| {
        s.captured_cursor >= 3 && s.phase == "ASSEMBLING_UNCERTAIN"
    })
    .await;
    let status = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(status.received_bank_slot, Some(101));
    assert_eq!(status.complete_bank_slot, Some(100));
    assert_eq!(status.published_bank_slot, Some(100));
    assert!(status.receive_to_publish_ms.is_some());
    assert!(
        !baseline(&url).await.status().is_success(),
        "higher finalized bank without dependencies must suppress previous ready scope"
    );
    h.send_block(&c, 101, false).await;
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 4).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 101);
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_missing_finalized_block_replays_even_while_heartbeats_arrive() {
    let mut h = Harness::new().await;
    // Retain the heartbeats sent during the deadline window so replay is
    // governed by Bank completeness, not the fixture's smaller WAL budget.
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .max_replay_records = 64;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;

    h.save_manifest(&h.manifest(&first, 101));
    first.send.send(Ok(finalized(101))).await.unwrap();
    wait(&parser, |s| s.phase == "ASSEMBLING_UNCERTAIN").await;
    assert!(!baseline(&url).await.status().is_success());
    let heartbeats = tokio::spawn(async move {
        loop {
            if first.send.send(Ok(bytes(9, &[8, 1]))).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });
    let retry = h.connection().await;
    assert_eq!(retry.request.from_slot, Some(101));
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().last_error,
        "STREAM_FINALIZED_BLOCK_DEADLINE"
    );
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&retry, 101));
    h.send_block(&retry, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.replay_sufficient).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 101);
    heartbeats.abort();
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_rejects_conflicting_parent_accounts_even_with_matching_bank_hash() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    drop(first);

    let mut retry = h.connection().await;
    assert_eq!(retry.request.from_slot, Some(101));
    for _ in 0..2 {
        let mut bad = h.manifest(&retry, 101);
        bad.parent_accounts[0].lamports += 1;
        h.save_manifest(&bad);
        h.send_block(&retry, 101, false).await;
        retry = h.connection().await;
        assert_eq!(retry.request.from_slot, None);
        let status = parser.stream_status("solana:localnet").unwrap();
        assert_eq!(status.last_error, "STREAM_FINALIZED_PARENT_STATE_CONFLICT");
        assert_eq!(status.published_bank_slot, Some(100));
        assert!(!baseline(&url).await.status().is_success());
    }
    h.save_manifest(&h.manifest(&retry, 102));
    h.send_block(&retry, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(102)).await;
    assert!(!parser.stream_status("solana:localnet").unwrap().replay_sufficient);
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["history_gaps"].as_array().unwrap().last().unwrap()["from"], 101);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_first_excludes_proven_skips_but_keeps_an_unobserved_parent() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let mut expected = vec![json!({
        "from": 1, "to": 99, "reason": "HEAD_FIRST_CURRENT_BANK_BASELINE"
    })];
    for (slot, parent) in [(101, 99), (103, 101), (106, 104)] {
        let connection = h.connection().await;
        assert_eq!(connection.request.from_slot, None);
        let mut manifest = h.manifest(&connection, slot);
        manifest.parent = h.manifest(&connection, parent + 1).parent;
        manifest.skipped_slots = (parent + 1..slot).collect();
        for account in &mut manifest.parent_accounts {
            account.write_slot = parent;
            account.write_bank_id = parent + 100;
            account.write_version = parent - 98;
        }
        h.save_manifest(&manifest);
        h.send_block_from(&connection, slot, parent, true).await;
        wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(slot)).await;
        let status = parser.stream_status("solana:localnet").unwrap();
        assert!(!status.replay_sufficient);
        if slot == 106 {
            expected.push(json!({
                "from": 104, "to": 104, "reason": "HEAD_FIRST_YELLOWSTONE_REPLAY_EXPIRED"
            }));
        }
        let snapshot: Value = baseline(&url).await.json().await.unwrap();
        assert_eq!(snapshot["history_gaps"], json!(expected));
        // The server cannot replay from slot + 1 on the next connection.
        h.replay_floor.store(slot + 2, Ordering::SeqCst);
    }
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_skip_manifest_does_not_interrupt_a_pending_parent_bank() {
    let mut h = Harness::new().await;
    // Hold one connection across the pending parent and later skip manifest.
    let stream = h
        .cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap();
    stream.connect_timeout_ms = 5_000;
    stream.idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let connection = h.connection().await;
    h.save_manifest(&h.manifest(&connection, 100));
    h.send_block(&connection, 100, true).await;
    wait(&parser, |status| status.phase == "LIVE").await;

    let pending = h.manifest(&connection, 101);
    h.save_manifest(&pending);
    h.send_block(&connection, 101, false).await;

    let mut later = h.manifest(&connection, 103);
    later.parent = pending.bank;
    later.skipped_slots = vec![102];
    for account in &mut later.parent_accounts {
        account.write_slot = 101;
        account.write_bank_id = 201;
        account.write_version = 3;
    }
    h.save_manifest(&later);
    connection
        .send
        .send(Ok(finalized_bank(103, 101, 203)))
        .await
        .unwrap();
    wait(&parser, |status| {
        status.phase == "ASSEMBLING_UNCERTAIN" && status.received_bank_slot == Some(103)
    })
    .await;
    assert!(!baseline(&url).await.status().is_success());

    connection.send.send(Ok(finalized(101))).await.unwrap();
    h.send_block_from(&connection, 103, 101, false).await;
    wait(&parser, |status| {
        status.phase == "LIVE" && status.published_bank_slot == Some(103)
    })
    .await;
    let status = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(status.session_id, connection.session);
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(
        snapshot["history_gaps"],
        json!([{"from":1,"to":99,"reason":"HEAD_FIRST_CURRENT_BANK_BASELINE"}])
    );
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_assembles_and_archives_when_the_first_replay_frame_is_a_descendant() {
    let mut h = Harness::new().await;
    h.cfg.config.startup.max_baseline_age_ms = 15_000;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    // The test waits for a durable descendant and an HTTP readiness check
    // before delivering its parent. Allow both operations under parallel load.
    cfg.connect_timeout_ms = 3_000;
    cfg.idle_timeout_ms = 4_000;
    cfg.wal_ack_timeout_ms = 3_000;
    cfg.max_wal_records = 8;
    cfg.max_replay_records = 4;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |status| {
        status.phase == "LIVE"
            && status.session_id == first.session
            && status.published_bank_slot == Some(100)
    })
    .await;
    drop(first);

    let retry = h.connection().await;
    assert_eq!(retry.request.from_slot, Some(101));
    let first_replayed = h.manifest(&retry, 101);
    let mut later = h.manifest(&retry, 103);
    later.parent = first_replayed.bank.clone();
    later.skipped_slots = vec![102];
    for account in &mut later.parent_accounts {
        account.write_slot = 101;
        account.write_bank_id = 201;
        account.write_version = 3;
    }
    h.save_manifest(&later);
    h.send_block_from(&retry, 103, 101, true).await;
    wait(&parser, |status| {
        status.phase == "AWAITING_NATIVE_MANIFEST"
            && status.session_id == retry.session
            && status.buffered_frames == 1
    })
    .await;
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&first_replayed);
    h.send_block(&retry, 101, true).await;
    wait(&parser, |status| {
        status.phase == "LIVE"
            && status.session_id == retry.session
            && status.replay_sufficient
            && status.published_bank_slot == Some(103)
    })
    .await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 103);
    assert_eq!(snapshot["history_gaps"].as_array().unwrap().len(), 1);

    h.save_manifest(&h.manifest(&retry, 104));
    h.send_block(&retry, 104, true).await;
    let _next = h.connection().await;
    let archive = h.directory.0.join("state/yellowstone/solana-localnet.archives");
    let segment = std::fs::read_dir(archive)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    let manifest: Value =
        serde_json::from_slice(&std::fs::read(segment.join("OWNER_SEGMENT.json")).unwrap()).unwrap();
    let audited = xone_solana_ingest::verify_archived_segment(
        &h.cfg,
        "solana:localnet",
        &segment,
        manifest["checksum"].as_str().unwrap(),
    )
    .unwrap();
    let slots = audited["banks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|bank| bank["bank"]["slot"].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(slots, vec![100, 101, 103, 104]);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_keeps_the_durable_parent_when_a_higher_finalized_bank_waits() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    drop(first);

    let retry = h.connection().await;
    assert_eq!(retry.request.from_slot, Some(101));
    h.save_manifest(&h.manifest(&retry, 101));
    h.save_manifest(&h.manifest(&retry, 102));
    h.send_block(&retry, 101, false).await;
    retry.send.send(Ok(finalized(102))).await.unwrap();
    wait(&parser, |s| s.phase == "ASSEMBLING_UNCERTAIN").await;
    retry.send.send(Ok(finalized(101))).await.unwrap();
    h.send_block(&retry, 102, false).await;
    wait(&parser, |s| s.phase == "LIVE" && s.replay_sufficient).await;

    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 102);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replayed_bank_can_expire_before_the_continuous_boundary_is_fresh() {
    let mut h = Harness::new().await;
    let chain = "solana:localnet";
    // Keep the initial replay request fresh under a slow disk. The old
    // manifest is still aged past this bound below, so expiry remains real.
    let max_age = 10_000;
    h.cfg.config.startup.max_baseline_age_ms = max_age;
    let cfg = h.cfg.config.yellowstone.get_mut(chain).unwrap();
    cfg.connect_timeout_ms = 5_000;
    // Keep the replay session alive while the intentionally old manifest ages
    // past max_age. This is an outer transport guard, not the freshness bound.
    cfg.idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    let manifest = h.manifest(&first, 100);
    h.save_manifest(&manifest);
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let before: Value = baseline(&url).await.json().await.unwrap();
    drop(first);

    let replay = h.connection().await;
    assert_eq!(replay.request.from_slot, Some(101));
    // Neighboring Banks can share a timestamp. Wait until it expires after
    // the fresh durable checkpoint has already selected continuous replay.
    let mut old = h.manifest(&replay, 101);
    old.timestamp_ms = manifest.timestamp_ms;
    let expires = old.timestamp_ms + max_age + 1;
    let wait_ms = expires.saturating_sub(xone_observability::now_ms());
    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
    h.save_manifest(&old);
    h.send_block(&replay, 101, true).await;
    wait(&parser, |s| {
        s.phase == "AWAITING_FRESH_BANK" && s.complete_bank_slot == Some(101)
    })
    .await;
    let pending = parser.stream_status(chain).unwrap();
    assert_eq!(pending.session_id, replay.session);
    assert_eq!(pending.published_bank_slot, Some(100));
    assert_eq!(pending.committed_cursor, 2);
    assert!(!pending.replay_sufficient);
    assert!(!baseline(&url).await.status().is_success());

    h.save_manifest(&h.manifest(&replay, 102));
    h.send_block(&replay, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.replay_sufficient).await;
    assert_eq!(parser.stream_status(chain).unwrap().session_id, replay.session);
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["reference"]["block"]["number_or_slot"], 102);
    assert_eq!(after["history_gaps"], before["history_gaps"]);
    let evidence: Value = serde_json::from_str(after["source"].as_str().unwrap()).unwrap();
    let intermediate = evidence["intermediate_manifests"].as_array().unwrap();
    assert_eq!(intermediate.len(), 1);
    assert_eq!(intermediate[0]["blockhash"], blockhash(101));
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn intermediate_bank_does_not_extend_higher_finalized_deadline() {
    let mut h = Harness::new().await;
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 3_000;
    cfg.wal_ack_timeout_ms = 3_000;
    cfg.idle_timeout_ms = 8_000;
    let finalized_budget = Duration::from_millis(cfg.idle_timeout_ms);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;

    h.save_manifest(&h.manifest(&first, 101));
    h.save_manifest(&h.manifest(&first, 102));
    let notice_sent = tokio::time::Instant::now();
    first.send.send(Ok(finalized(102))).await.unwrap();
    wait(&parser, |s| s.phase == "ASSEMBLING_UNCERTAIN").await;
    let notice_observed = tokio::time::Instant::now();
    tokio::time::sleep(finalized_budget / 2).await;
    h.send_block(&first, 101, true).await;
    wait(&parser, |s| {
        s.session_id == first.session && s.captured_cursor >= 5 && s.complete_bank_slot == Some(101)
    })
    .await;
    assert!(!baseline(&url).await.status().is_success());

    // Observe retirement of the old session before a restarted deadline could
    // expire. WAL shutdown and the next gRPC handshake have their own budget.
    let cutoff = notice_observed + finalized_budget + Duration::from_secs(2);
    tokio::time::timeout_at(cutoff, async {
        loop {
            let status = parser.stream_status("solana:localnet").unwrap();
            if (status.session_id == first.session && status.phase == "DRAIN_AND_MARK_UNCERTAIN")
                || status.last_error == "STREAM_FINALIZED_BLOCK_DEADLINE"
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("intermediate Bank extended the higher finalized deadline");
    assert!(notice_sent.elapsed() >= finalized_budget);
    let retry = tokio::time::timeout(Duration::from_secs(8), h.connections.recv())
        .await
        .expect("the expired session did not reconnect")
        .expect("the test source closed before replay");
    assert_eq!(retry.request.from_slot, Some(101));
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().last_error,
        "STREAM_FINALIZED_BLOCK_DEADLINE"
    );
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&retry, 101));
    h.send_block(&retry, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.replay_sufficient).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 101);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_manifest_wait_respects_pending_finalized_deadline() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 3_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    drop(first);

    let replay = h.connection().await;
    assert_eq!(replay.request.from_slot, Some(101));
    // The earlier Bank's manifest supplies the session anchor. Give the
    // higher boundary its own proof, while withholding slot 103's proof.
    h.save_manifest(&h.manifest(&replay, 101));
    h.send_block(&replay, 101, false).await;
    h.save_manifest(&h.manifest(&replay, 102));
    replay.send.send(Ok(finalized(102))).await.unwrap();
    wait(&parser, |s| s.phase == "ASSEMBLING_UNCERTAIN").await;
    replay.send.send(Ok(finalized(103))).await.unwrap();
    wait(&parser, |s| s.phase == "AWAITING_NATIVE_MANIFEST").await;
    assert!(!baseline(&url).await.status().is_success());

    let head = tokio::time::timeout(Duration::from_secs(2), h.connection())
        .await
        .expect("native manifest wait exceeded the finalized deadline");
    assert_eq!(head.request.from_slot, None);
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().last_error,
        "STREAM_FINALIZED_BLOCK_DEADLINE"
    );
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&head, 103));
    h.send_block(&head, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE" && !s.replay_sufficient).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 103);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_owner_keeps_the_durable_frame_while_a_native_manifest_is_late() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 1_500;
    cfg.idle_timeout_ms = 2_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    let chain = "solana:localnet";
    for (slot, prior_cursor) in [(100, 0), (101, 2)] {
        h.send_block(&c, slot, true).await;
        wait(&parser, |s| {
            s.phase == "AWAITING_NATIVE_MANIFEST" && s.buffered_frames == 1
        })
        .await;
        let pending = parser.stream_status(chain).unwrap();
        assert_eq!(pending.session_id, c.session);
        assert_eq!(pending.captured_cursor, prior_cursor + 2);
        assert_eq!(pending.committed_cursor, prior_cursor);
        assert!(!baseline(&url).await.status().is_success());

        h.save_manifest(&h.manifest(&c, slot));
        wait(&parser, |s| {
            s.phase == "LIVE" && s.committed_cursor == prior_cursor + 2
        })
        .await;
        let current = parser.stream_status(chain).unwrap();
        assert_eq!(current.session_id, c.session);
        assert_eq!(current.wal_generation, pending.wal_generation);
        assert_eq!(current.captured_cursor, prior_cursor + 2);
        let snapshot: Value = baseline(&url).await.json().await.unwrap();
        assert_eq!(snapshot["reference"]["block"]["number_or_slot"], slot);
    }

    h.send_block(&c, 102, true).await;
    wait(&parser, |s| s.phase == "AWAITING_NATIVE_MANIFEST").await;
    let next = tokio::time::timeout(Duration::from_secs(3), h.connection())
        .await
        .expect("a missing live manifest must expire within the original deadline");
    assert_ne!(next.session, c.session);
    assert_eq!(next.request.from_slot, Some(102));
    assert_eq!(
        parser.stream_status(chain).unwrap().last_error,
        "STREAM_NATIVE_MANIFEST_TIMEOUT"
    );
    assert!(!baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_first_keeps_the_session_through_expired_direct_and_buffered_banks() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 2000;
    cfg.idle_timeout_ms = 2000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    assert_eq!(c.request.from_slot, None);

    let mut expired = h.manifest(&c, 100);
    expired.timestamp_ms = 1;
    h.save_manifest(&expired);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "AWAITING_FRESH_BANK" && s.captured_cursor == 2).await;

    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "AWAITING_NATIVE_MANIFEST").await;
    let mut expired = h.manifest(&c, 102);
    expired.timestamp_ms = 1;
    h.save_manifest(&expired);
    h.send_block(&c, 102, true).await;
    wait(&parser, |s| s.phase == "AWAITING_FRESH_BANK" && s.captured_cursor == 6).await;
    let pending = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(pending.session_id, c.session);
    assert_eq!(pending.committed_cursor, 0);
    assert!(!baseline(&url).await.status().is_success());

    h.save_manifest(&h.manifest(&c, 103));
    h.send_block(&c, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 8).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 103);
    assert_eq!(snapshot["history_gaps"], json!([
        {"from":1,"to":102,"reason":"HEAD_FIRST_CURRENT_BANK_BASELINE"}
    ]));
    assert_eq!(parser.stream_status("solana:localnet").unwrap().session_id, c.session);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn head_first_assembles_a_buffered_bank_while_the_latest_manifest_is_missing() {
    for parent in [100, 99] {
        check_buffered_head_first(parent).await;
    }
}

async fn check_buffered_head_first(parent: u64) {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 2_000;
    cfg.idle_timeout_ms = 2_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    assert_eq!(c.request.from_slot, None);

    h.send_block(&c, parent, true).await;
    wait(&parser, |s| s.phase == "AWAITING_NATIVE_MANIFEST").await;
    h.send_block_from(&c, 101, parent, true).await;
    h.send_block(&c, 102, true).await;
    wait(&parser, |s| s.captured_cursor == 6 && s.buffered_frames == 5).await;

    let mut bank = h.manifest(&c, 101);
    let anchor = h.manifest(&c, parent + 1);
    bank.parent = anchor.parent;
    bank.parent_accounts = anchor.parent_accounts;
    bank.skipped_slots = (parent + 1..101).collect();
    h.save_manifest(&bank);
    wait(&parser, |s| {
        s.complete_bank_slot == Some(101)
            && s.received_bank_slot == Some(102)
            && s.phase == "AWAITING_NATIVE_MANIFEST"
    })
    .await;
    let pending = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(pending.session_id, c.session);
    assert_eq!(pending.published_bank_slot, None);
    assert_eq!(pending.committed_cursor, 0);
    assert!(!baseline(&url).await.status().is_success());

    h.save_manifest(&h.manifest(&c, 102));
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 6).await;
    let current = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(current.session_id, c.session);
    assert_eq!(current.buffered_frames, 0);
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 102);
    let evidence: Value = serde_json::from_str(snapshot["source"].as_str().unwrap()).unwrap();
    let intermediate = evidence["intermediate_manifests"].as_array().unwrap();
    assert_eq!(intermediate.len(), 1);
    assert_eq!(intermediate[0]["blockhash"], blockhash(101));
    let reason = "HEAD_FIRST_CURRENT_BANK_BASELINE";
    let expected = if parent == 99 {
        json!([
            {"from": 1, "to": 99, "reason": reason},
            {"from": 101, "to": 101, "reason": reason}
        ])
    } else {
        json!([{"from": 1, "to": 101, "reason": reason}])
    };
    assert_eq!(snapshot["history_gaps"], expected);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_buffered_finalized_boundary_keeps_the_intermediate_bank_unpublished() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.connect_timeout_ms = 2_000;
    cfg.idle_timeout_ms = 2_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;

    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "AWAITING_NATIVE_MANIFEST").await;
    h.send_block(&c, 102, true).await;
    wait(&parser, |s| s.captured_cursor == 6 && s.buffered_frames == 3).await;
    assert!(!baseline(&url).await.status().is_success());

    h.save_manifest(&h.manifest(&c, 101));
    wait(&parser, |s| {
        s.received_bank_slot == Some(102)
            && s.complete_bank_slot == Some(101)
            && s.phase == "AWAITING_NATIVE_MANIFEST"
    })
    .await;
    let pending = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(pending.published_bank_slot, Some(100));
    assert_eq!(pending.committed_cursor, 2);
    assert!(!baseline(&url).await.status().is_success());

    h.save_manifest(&h.manifest(&c, 102));
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 6).await;
    let current = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(current.session_id, c.session);
    assert_eq!(current.buffered_frames, 0);
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 102);
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn buffered_finalized_conflicts_abort_before_the_native_manifest_arrives() {
    for (parent, bank_id, error) in [
        (101, 999, "STREAM_FINALIZED_FORK"),
        (100, 202, "STREAM_FINALIZED_PARENT_CONFLICT"),
    ] {
        let mut h = Harness::new().await;
        let chain = "solana:localnet";
        let cfg = h.cfg.config.yellowstone.get_mut(chain).unwrap();
        cfg.connect_timeout_ms = 2_000;
        cfg.idle_timeout_ms = 2_000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let connection = h.connection().await;
        h.save_manifest(&h.manifest(&connection, 100));
        h.send_block(&connection, 100, true).await;
        wait(&parser, |status| status.phase == "LIVE").await;

        h.send_block(&connection, 101, true).await;
        wait(&parser, |status| status.phase == "AWAITING_NATIVE_MANIFEST").await;
        for _ in 0..2 {
            connection.send.send(Ok(finalized(102))).await.unwrap();
        }
        wait(&parser, |status| status.buffered_frames == 3).await;
        connection
            .send
            .send(Ok(finalized_bank(102, parent, bank_id)))
            .await
            .unwrap();

        let replay = h.connection().await;
        assert_eq!(replay.request.from_slot, Some(101));
        let status = parser.stream_status(chain).unwrap();
        assert_eq!(status.last_error, error);
        assert_eq!(status.published_bank_slot, Some(100));
        assert_eq!(status.committed_cursor, 2);
        assert_eq!(status.captured_cursor, 7);
        assert!(!status.session_committed);
        parser.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn incomplete_first_replayed_bank_times_out_even_while_heartbeats_arrive() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    h.save_manifest(&h.manifest(&first, 100));
    h.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    drop(first);

    let replay = h.connection().await;
    assert_eq!(replay.request.from_slot, Some(101));
    h.save_manifest(&h.manifest(&replay, 101));
    replay.send.send(Ok(finalized(101))).await.unwrap();
    assert!(!baseline(&url).await.status().is_success());
    let heartbeats = tokio::spawn(async move {
        loop {
            if replay.send.send(Ok(bytes(9, &[8, 1]))).await.is_err() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    let head = h.connection().await;
    assert_eq!(head.request.from_slot, None);
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().last_error,
        "STREAM_FINALIZED_BLOCK_DEADLINE"
    );
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&head, 102));
    h.send_block(&head, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && !s.replay_sufficient).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 102);
    assert_eq!(
        snapshot["history_gaps"],
        json!([
            {"from": 1, "to": 99, "reason": "HEAD_FIRST_CURRENT_BANK_BASELINE"},
            {"from": 101, "to": 101, "reason": "HEAD_FIRST_SOURCE_SESSION_CONTINUITY_UNPROVEN"}
        ])
    );
    heartbeats.abort();
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_finalized_owner_does_not_request_unfinalized_bank_manifests() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    assert_eq!(
        c.request.slots["scope"].filter_by_commitment,
        Some(true),
        "normal finalized owner must not demand a completed future-bank manifest on CreatedBank"
    );
    assert_eq!(c.request.slots["scope"].interslot_updates, Some(false));
    parser.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn full_wal_before_first_bank_preserves_raw_frames_and_reopens_ingestion() {
    use xone_solana_ingest::{verify_archived_bank, verify_archived_segment};

    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.max_wal_records = 6;
    cfg.max_replay_records = 4;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = h.connection().await;
    for _ in 0..=6 {
        first.send.send(Ok(bytes(9, &[8, 1]))).await.unwrap();
    }
    let next = h.connection().await;
    assert_ne!(next.session, first.session);
    assert_eq!(next.request.from_slot, None);
    assert!(!baseline(&url).await.status().is_success());

    let archive = h
        .directory
        .0
        .join("state/yellowstone/solana-localnet.archives");
    let segment = std::fs::read_dir(archive)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert!(!segment.join("OWNER_SEGMENT.json").exists());
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(segment.join("FRAME_ONLY_SEGMENT.json")).unwrap(),
    )
    .unwrap();
    let checksum = manifest["checksum"].as_str().unwrap();
    let audit = verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum).unwrap();
    assert_eq!(audit["scope"], "offline-frame-only-wal-segment");
    assert_eq!(audit["verified_frames"], 6);
    assert_eq!(audit["sessions"], json!([first.session]));
    assert_eq!(audit["last_cursor"], manifest["last_cursor"]);
    assert_eq!(
        verify_archived_bank(&h.cfg, "solana:localnet", &segment, checksum, 110, &blockhash(110))
            .unwrap_err()
            .0,
        "WAL_ARCHIVED_BANK_NOT_FOUND"
    );

    h.save_manifest(&h.manifest(&next, 110));
    h.send_block(&next, 110, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 2).await;
    let snapshot: Value = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 110);
    assert_eq!(
        snapshot["history_gaps"],
        json!([{"from": 1, "to": 109, "reason": "HEAD_FIRST_CURRENT_BANK_BASELINE"}])
    );
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn expired_primary_window_checks_backup_before_publishing_a_gap() {
    for backup_floor in [101, 105] {
        let mut primary = Harness::new().await;
        let mut backup = Harness::new().await;
        let mut source = backup.cfg.config.yellowstone["solana:localnet"].primary_source();
        source.source_id = "backup-geyser".into();
        primary
            .cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .failover_sources
            .push(source);
        let parser = Parser::new(primary.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let (url, http) = api(&parser).await;
        let first = primary.connection().await;
        primary.save_manifest(&primary.manifest(&first, 100));
        primary.send_block(&first, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 2).await;
        primary.replay_floor.store(105, Ordering::SeqCst);
        backup.replay_floor.store(backup_floor, Ordering::SeqCst);
        drop(first);

        let replayed = backup_floor == 101;
        let (source, connection, slot, source_id) = if replayed {
            let connection = backup.connection().await;
            assert_eq!(connection.request.from_slot, Some(101));
            assert!(primary.connections.try_recv().is_err());
            (&backup, connection, 101, "backup-geyser")
        } else {
            let connection = primary.connection().await;
            assert_eq!(connection.request.from_slot, None);
            assert!(backup.connections.try_recv().is_err());
            (&primary, connection, 110, "public-geyser")
        };
        assert!(!baseline(&url).await.status().is_success());
        let mut manifest = source.manifest(&connection, slot);
        manifest.source_id = source_id.into();
        source.save_manifest(&manifest);
        source.send_block(&connection, slot, true).await;
        wait(&parser, |s| {
            s.phase == "LIVE" && s.published_bank_slot == Some(slot)
        })
        .await;
        let status = parser.stream_status("solana:localnet").unwrap();
        assert_eq!(status.replay_sufficient, replayed);
        assert_eq!(status.source_switches, if replayed { 1 } else { 2 });
        let snapshot: Value = baseline(&url)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let mut expected = vec![json!({"from":1,"to":99,"reason":"HEAD_FIRST_CURRENT_BANK_BASELINE"})];
        if !replayed {
            expected.push(json!({"from":101,"to":109,"reason":"HEAD_FIRST_YELLOWSTONE_REPLAY_EXPIRED"}));
        }
        assert_eq!(snapshot["history_gaps"], json!(expected));
        parser.close().await;
        http.close().await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_failover_replays_from_the_committed_bank_and_seals_both_sources() {
    let mut primary = Harness::new().await;
    let mut backup = Harness::new().await;
    let mut source = backup.cfg.config.yellowstone["solana:localnet"].primary_source();
    source.source_id = "backup-geyser".into();
    let cfg = primary.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.failover_sources.push(source);
    cfg.max_stream_slots = 2;
    cfg.max_replay_records = 100;

    let parser = Parser::new(primary.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = primary.connection().await;
    primary.save_manifest(&primary.manifest(&first, 100));
    primary.send_block(&first, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.committed_cursor == 2).await;
    let filename = format!("{}-100-200.json", first.session);
    let active = primary.directory.0.join("state/yellowstone/solana-localnet");
    assert!(active.join("CAPTURED_MANIFESTS").join(&filename).is_file());
    std::fs::remove_file(primary.directory.0.join("manifests").join(filename)).unwrap();
    drop(first);

    let retry = primary.connection().await;
    assert_eq!(retry.request.from_slot, Some(101));
    assert!(!baseline(&url).await.status().is_success());
    let heartbeats = tokio::spawn(async move {
        while retry.send.send(Ok(bytes(9, &[8, 1]))).await.is_ok() {
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
    });

    let next = backup.connection().await;
    heartbeats.abort();
    assert_eq!(next.request.from_slot, Some(101));
    let status = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(status.source_id, "backup-geyser");
    assert_eq!(status.source_switches, 1);
    assert_eq!(status.last_error, "STREAM_BANK_PROGRESS_DEADLINE");
    assert!(!baseline(&url).await.status().is_success());
    let mut second = backup.manifest(&next, 101);
    second.source_id = "backup-geyser".into();
    backup.save_manifest(&second);
    backup.send_block(&next, 101, true).await;

    let restarted = backup.connection().await;
    assert_eq!(restarted.request.from_slot, Some(102));
    let archive = primary.directory.0.join("state/yellowstone/solana-localnet.archives");
    let segment = std::fs::read_dir(archive).unwrap().next().unwrap().unwrap().path();
    assert!(!segment.join("CAPTURED_MANIFESTS").exists());
    let manifest: Value = serde_json::from_slice(
        &std::fs::read(segment.join("OWNER_SEGMENT.json")).unwrap(),
    )
    .unwrap();
    let checksum = manifest["checksum"].as_str().unwrap();
    let report = xone_solana_ingest::verify_archived_segment(
        &primary.cfg, "solana:localnet", &segment, checksum,
    ).unwrap();
    let banks = report["banks"].as_array().unwrap();
    assert_eq!(banks.len(), 2);
    assert_eq!(banks[0]["source_id"], "public-geyser");
    assert_eq!(banks[1]["source_id"], "backup-geyser");
    assert_eq!(banks[1]["blockhash"], blockhash(101));
    let mut after_retirement = primary.cfg.clone();
    after_retirement.config.yellowstone.get_mut("solana:localnet").unwrap().failover_sources.clear();
    let retired_source_report = xone_solana_ingest::verify_archived_segment(
        &after_retirement, "solana:localnet", &segment, checksum,
    ).unwrap();
    assert_eq!(retired_source_report, report);
    let retired_bank = xone_solana_ingest::verify_archived_bank(
        &after_retirement, "solana:localnet", &segment, checksum, 101, &blockhash(101),
    ).unwrap();
    assert_eq!(retired_bank["bank_evidence"]["selected"]["source_id"], "backup-geyser");
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_owner_rotates_only_committed_segments_and_never_restores_archived_session_ready() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.max_wal_records = 6;
    cfg.max_replay_records = 4;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    for slot in 100..=102 {
        let m = h.manifest(&c, slot);
        h.save_manifest(&m);
        h.send_block(&c, slot, true).await;
        wait(&parser, |s| s.committed_cursor >= (slot - 99) * 2).await;
    }
    let next = h.connection().await;
    assert_ne!(next.session, c.session);
    let archive = h
        .directory
        .0
        .join("state/yellowstone/solana-localnet.archives");
    assert!(
        archive.is_dir(),
        "a committed full segment must be archived before ingestion can continue"
    );
    let (url, http) = api(&parser).await;
    assert!(
        !baseline(&url).await.status().is_success(),
        "archived receipt session is not live authority"
    );
    let m = h.manifest(&next, 103);
    h.save_manifest(&m);
    h.send_block(&next, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
    drop(next);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retained_bank_pair_rechecks_parent_state_across_sealed_segments() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.max_stream_slots = 1;
    cfg.archive_retention = Some(xone_config::ArchiveRetention { max_segments: 4, max_bytes: 32 << 20 });
    h.cfg.token = "test-native-bank-pair".into();
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let mut connection = h.connection().await;
    let mut pins = BTreeMap::new();
    let archive_root = h.directory.0.join("state/yellowstone/solana-localnet.archives");
    for slot in 100..=101 {
        let manifest = h.manifest(&connection, slot);
        let segment = format!("{}-2", connection.session);
        h.save_manifest(&manifest);
        h.send_block(&connection, slot, true).await;
        connection = h.connection().await;
        let archive = archive_root.join(&segment);
        let receipt: Value = serde_json::from_slice(&std::fs::read(archive.join("OWNER_SEGMENT.json")).unwrap()).unwrap();
        let checksum = receipt["checksum"].as_str().unwrap();
        pins.insert(slot, format!("{segment}/{checksum}/{slot}/{}", blockhash(slot)));
    }
    // Independently start from a Bank with a different parent account state.
    // This archive is internally consistent but cannot extend the first owner.
    let mut other = Harness::new().await;
    other.cfg.config.yellowstone.get_mut("solana:localnet").unwrap().max_stream_slots = 1;
    let other_parser = Parser::new(other.cfg.clone()).unwrap();
    other_parser.start().await.unwrap();
    let other_connection = other.connection().await;
    let mut manifest = other.manifest(&other_connection, 102);
    manifest.parent_accounts[0].lamports += 1;
    other.save_manifest(&manifest);
    other.send_block(&other_connection, 102, true).await;
    let _other_next = other.connection().await;
    other_parser.close().await;
    let segment = format!("{}-2", other_connection.session);
    let other_archive = other.directory.0.join("state/yellowstone/solana-localnet.archives").join(&segment);
    let archive = archive_root.join(&segment);
    std::fs::rename(other_archive, &archive).unwrap();
    let receipt: Value = serde_json::from_slice(&std::fs::read(archive.join("OWNER_SEGMENT.json")).unwrap()).unwrap();
    let checksum = receipt["checksum"].as_str().unwrap();
    pins.insert(102, format!("{segment}/{checksum}/102/{}", blockhash(102)));
    let (url, http) = api(&parser).await;
    let root = format!("{url}/internal/chains/solana:localnet");
    let pair_url = |first, second| format!("{root}/history-native-bank-pair/{}/{}", pins[&first], pins[&second]);
    let client = reqwest::Client::new();
    let pair = pair_url(100, 101);
    assert_eq!(client.get(&pair).send().await.unwrap().status(), reqwest::StatusCode::UNAUTHORIZED);
    let reports: Vec<Value> = client.get(&pair).bearer_auth(&h.cfg.token).send().await.unwrap()
        .error_for_status().unwrap().json().await.unwrap();
    assert_eq!(reports.len(), 2);
    assert_ne!(reports[0]["checksum"], reports[1]["checksum"]);
    assert_eq!(reports[0]["bank_evidence"]["selected"]["block"]["hash"], blockhash(100));
    assert_eq!(reports[1]["bank_evidence"]["selected"]["block"]["parent_hash"], blockhash(100));
    let standalone = client.get(format!("{root}/history-native-bank/{}", pins[&102]))
        .bearer_auth(&h.cfg.token).send().await.unwrap();
    assert_eq!(standalone.status(), reqwest::StatusCode::OK);
    let conflict = client.get(pair_url(101, 102)).bearer_auth(&h.cfg.token).send().await.unwrap();
    assert_eq!(conflict.status(), reqwest::StatusCode::CONFLICT);
    assert_eq!(conflict.json::<Value>().await.unwrap()["error"], "WAL_ARCHIVED_BANK_DISCONTINUITY");
    parser.close().await;
    http.close().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_public_bank_observer_exports_completion_into_real_grpc_owner_scope() {
    use xone_bank_source::{FrozenAccount, NativeIdentity, Observer, SourceConfig};
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    let mut source = Observer::new(SourceConfig {
        chain_key: "solana:localnet".into(),
        genesis_hash: "localnet".into(),
        source_id: "public-geyser".into(),
        catalog_file: h.directory.0.join("catalog.json"),
        manifest_directory: h.directory.0.join("manifests"),
        max_bytes: 8 * 1024 * 1024,
        max_updates: 1024,
        max_banks: 16,
        max_sessions: 4,
        refs_endpoint: None,
        refs_token_file: None,
        shared_reclamation: false,
    })
    .unwrap();
    source.genesis("localnet").unwrap();
    // A real native notification path is required; account bytes come from the
    // separate immutable Bank read below, never from the received Geyser block.
    let rows = h.manifest(&c, 100).parent_accounts;
    for (index, row) in rows.iter().enumerate() {
        let mut r = row.clone();
        r.write_slot = 99;
        r.write_bank_id = 199;
        r.write_version = if index == 0 { 0 } else { 1 };
        source
            .observe(serde_json::from_value(serde_json::to_value(r).unwrap()).unwrap())
            .unwrap();
    }
    let native = |id: &str| {
        let a = &h.accounts[id];
        Ok(FrozenAccount {
            pubkey: id.into(),
            owner: a.owner.clone(),
            lamports: 1,
            executable: false,
            rent_epoch: 0,
            data_base64: STANDARD.encode(&a.data),
        })
    };
    let now = xone_observability::now_ms();
    source
        .frozen(
            NativeIdentity {
                slot: 99,
                bank_id: 199,
                blockhash: blockhash(99),
                state_hash: blockhash(90),
                parent_bank_id: None,
                timestamp_ms: now,
            },
            native,
        )
        .unwrap();
    for row in rows {
        let mut r = row;
        r.write_slot = 100;
        r.write_bank_id = 200;
        r.write_version = 2;
        source
            .observe(serde_json::from_value(serde_json::to_value(r).unwrap()).unwrap())
            .unwrap();
    }
    let mut repeated = h.manifest(&c, 100).parent_accounts.remove(0);
    repeated.write_slot = 100;
    repeated.write_bank_id = 200;
    repeated.write_version = 3;
    h.wire_versions.insert(repeated.pubkey.clone(), 3);
    source
        .observe(serde_json::from_value(serde_json::to_value(repeated).unwrap()).unwrap())
        .unwrap();
    let manifests = source
        .frozen(
            NativeIdentity {
                slot: 100,
                bank_id: 200,
                blockhash: blockhash(100),
                state_hash: blockhash(91),
                parent_bank_id: Some(199),
                timestamp_ms: now,
            },
            native,
        )
        .unwrap();
    assert_eq!(
        manifests.len(),
        1,
        "normal subscription must register a bounded public native-source session request"
    );
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn subset_first_and_requested_scope_publish_through_same_owner_without_file_ready() {
    let mut h = Harness::new().await;
    let mut pool = h.catalog.pools[0].clone();
    let old = pool.id.clone();
    let id = bs58::encode([42u8; 32]).into_string();
    pool.id = id.clone();
    pool.accounts[0] = id.clone();
    let a = &h.accounts[&old];
    h.accounts.insert(
        id.clone(),
        Account {
            owner: a.owner.clone(),
            data: a.data.clone(),
        },
    );
    h.catalog.pools.push(pool);
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    let m = h.manifest(&c, 100);
    h.save_manifest(&m);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let before: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(
        before["pools"].as_array().unwrap().len(),
        1,
        "startup subset must not wait to decode/publish every catalog pool"
    );
    let reply=reqwest::Client::new().post(format!("{url}/internal/chains/solana:localnet/ensure-pool-scope")).json(&json!({"pool_ids":[id],"expected_online_generation":before["reference"]["online_generation"]})).send().await.unwrap();
    assert_eq!(reply.status(), 200);
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["pools"].as_array().unwrap().len(), 2);
    assert!(
        after["reference"]["online_generation"].as_u64().unwrap()
            > before["reference"]["online_generation"].as_u64().unwrap()
    );
    assert_eq!(after["reference"]["block"], before["reference"]["block"]);
    let bootstrap = reqwest::Client::new()
        .get(format!("{url}/internal/chains/solana:localnet/bootstrap"))
        .send()
        .await
        .unwrap();
    assert_eq!(bootstrap.status(), 200);
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn startup_waits_for_native_manifest_on_same_session_without_promoting_old_raw_frames() {
    let mut h = Harness::new().await;
    // Allow the same session to wait for its native manifest on a slow disk
    // instead of reconnecting under the fixture's short transport deadlines.
    let stream = h
        .cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap();
    stream.connect_timeout_ms = 5_000;
    stream.idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| {
        s.captured_cursor >= 2 && s.session_id == c.session
    })
    .await;
    let m = h.manifest(&c, 101);
    h.save_manifest(&m);
    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let snapshot: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(snapshot["reference"]["block"]["number_or_slot"], 101);
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().session_id,
        c.session
    );
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_cannot_publish_a_known_conflicting_finalized_parent() {
    let mut h = Harness::new().await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 5_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    let m = h.manifest(&c, 100);
    h.save_manifest(&m);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let old: Value = baseline(&url).await.error_for_status().unwrap().json().await.unwrap();
    assert_eq!(old["reference"]["block"]["number_or_slot"], 100);
    let client = reqwest::Client::new();
    let readiness_url = format!("{url}/health/ready");
    assert_eq!(client.get(&readiness_url).send().await.unwrap().status(), 200);
    drop(c);
    let c2 = h.connection().await;
    assert_eq!(c2.request.from_slot, Some(101));
    let mut m = h.manifest(&c2, 101);
    m.parent.blockhash = blockhash(55);
    h.wire_parent_hash = Some(m.parent.blockhash.clone());
    h.save_manifest(&m);
    h.send_block(&c2, 101, true).await;
    // The next subscription opens after the replay session exits. Keep it
    // idle while observing the first rejection from the conflicting session.
    let head = h.connection().await;
    assert_eq!(head.request.from_slot, None);
    let rejected = parser.stream_status("solana:localnet").unwrap();
    assert_eq!(rejected.last_error, "STREAM_REPLAY_PARENT_UNPROVEN");
    assert_eq!(rejected.published_bank_slot, Some(100));
    assert!(!rejected.session_committed);
    assert_eq!(baseline(&url).await.status(), 503);
    assert_eq!(client.get(&readiness_url).send().await.unwrap().status(), 503);
    parser.close().await;
    http.close().await;
    drop(parser);
    let chain = &h.cfg.config.chains[0];
    let store = xone_solana_ingest::store::Store::open(
        &h.directory.0.join("state/solana-localnet"),
        &chain.owner_service,
        chain.assignment_version,
    )
    .unwrap();
    let old_sequence = old["reference"]["journal_seq"].as_u64().unwrap();
    let records = store.journal(old_sequence, 2).unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].kind, "ONLINE_SCOPE_REVOKED");
    let persisted = store.persisted_snapshot().unwrap().unwrap();
    let mut expected = old["reference"].clone();
    expected["journal_seq"] = json!(old_sequence + 1);
    assert_eq!(serde_json::to_value(persisted.reference).unwrap(), expected);
}

#[cfg(feature = "external-authority-tests")]
const NORMAL_AUTHORITY_TOPIC: &str = "canonical.solana-localnet.v1";

#[cfg(feature = "external-authority-tests")]
fn configure_normal_authority(h: &mut Harness, instance: &str) -> String {
    let dsn_path = std::env::var("XONE_AUTHORITY_TEST_DSN_FILE").expect("isolated PG DSN required");
    let broker = std::env::var("XONE_AUTHORITY_TEST_BROKER").expect("isolated Kafka required");
    h.cfg.control_dsn = std::fs::read_to_string(&dsn_path).unwrap();
    h.cfg.config.control.dsn_file = dsn_path;
    h.cfg.config.journal.transport = "kafka".into();
    h.cfg.config.journal.kafka.brokers = vec![broker.clone()];
    h.cfg.config.journal.kafka.topics =
        BTreeMap::from([("solana:localnet".into(), NORMAL_AUTHORITY_TOPIC.into())]);
    h.cfg.config.journal.kafka.transaction_timeout_ms = 4000;
    h.cfg.config.control.backend = "postgres".into();
    h.cfg.config.control.instance_id = instance.into();
    h.cfg.config.control.lease_ttl_ms = 30000;
    h.cfg.config.control.renewal_ms = 2000;
    h.cfg.config.control.min_commit_remaining_ms = 7000;
    h.cfg.config.startup.max_baseline_age_ms = 30000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 30000;
    broker
}

#[cfg(feature = "external-authority-tests")]
const FINALIZED_FLOOR_TOPIC: &str = "canonical.solana-localnet-floor-r67.v1";

#[cfg(feature = "external-authority-tests")]
async fn finalized_floor_tail(
    broker: &str,
) -> (xone_kafka_transport::Unit, xone_kafka_transport::Cursor) {
    let brokers = vec![broker.to_owned()];
    let (unit, cursor) = tokio::task::spawn_blocking(move || {
        xone_kafka_transport::tail(
            &brokers,
            FINALIZED_FLOOR_TOPIC,
            16 << 20,
            1024,
            Duration::from_secs(6),
        )
    })
    .await
    .unwrap()
    .unwrap();
    (unit.expect("committed Kafka floor"), cursor)
}

#[cfg(feature = "external-authority-tests")]
async fn finalized_floor_projection(dsn: &str) -> Value {
    let dsn = reqwest::Url::parse(dsn.trim()).expect("isolated PostgreSQL fixture URL required");
    assert_eq!(dsn.host_str(), Some("127.0.0.1"));
    let port = dsn.port().expect("isolated PostgreSQL fixture port");
    let database = dsn.path().strip_prefix('/').unwrap().to_owned();
    let output = tokio::task::spawn_blocking(move || {
        let mut command = if let Some(container) = std::env::var_os("XONE_AUTHORITY_TEST_PG_CONTAINER")
        {
            let mut command = std::process::Command::new("docker");
            command
                .args([
                    "exec",
                    "-e",
                    "PGOPTIONS=-c default_transaction_read_only=on -c statement_timeout=3000",
                ])
                .arg(container)
                .args(["psql", "-U", dsn.username(), "-d", &database]);
            command
        } else {
            let psql = std::env::var_os("XONE_AUTHORITY_PG_BIN")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("/usr/local/opt/postgresql@13/bin"))
                .join("psql");
            let mut command = std::process::Command::new(psql);
            command
                .env("PGHOST", "127.0.0.1")
                .env("PGPORT", port.to_string())
                .env("PGDATABASE", database)
                .env("PGUSER", dsn.username())
                .env("PGPASSWORD", dsn.password().unwrap_or_default())
                .env("PGSSLMODE", "disable")
                .env("PGCONNECT_TIMEOUT", "3")
                .env("PGOPTIONS", "-c default_transaction_read_only=on -c statement_timeout=3000");
            command
        };
        command
            .args(["-X", "-w", "-Aqt", "-v", "ON_ERROR_STOP=1", "-c"])
            .arg(
                "SELECT json_build_object('writer_epoch', l.writer_epoch,
                    'online_generation', l.online_generation,
                    'canonical_epoch', l.canonical_epoch, 'journal_seq', l.journal_seq,
                    'active', l.expires_at > clock_timestamp(),
                    'topic_name', b.topic_name, 'topic_id', replace(b.topic_id::text, '-', ''))
                 FROM xone.chain_lease l JOIN xone.chain_journal_binding b USING (chain_key)
                 WHERE l.chain_key = 'solana:localnet'",
            )
            .output()
    })
    .await
    .unwrap()
    .expect("invoke isolated PostgreSQL fixture psql");
    assert!(output.status.success(), "read isolated PostgreSQL projection");
    serde_json::from_slice(&output.stdout).expect("one PostgreSQL projection row")
}

#[cfg(feature = "external-authority-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with canonical.solana-localnet-floor-r67.v1"]
async fn actual_postgres_kafka_empty_owner_rejects_finalized_bank_regression() {
    let mut old = Harness::new().await;
    let broker = configure_normal_authority(&mut old, "finalized-floor-initial-owner");
    let configure_floor_topic = |h: &mut Harness| {
        h.cfg.config.journal.kafka.topics.insert(h.catalog.chain_key.clone(), FINALIZED_FLOOR_TOPIC.into());
    };
    configure_floor_topic(&mut old);
    let parser = Parser::new(old.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let connection = old.connection().await;
    for slot in [501, 502] {
        old.save_manifest(&old.manifest(&connection, slot));
        old.send_block(&connection, slot, true).await;
        wait(&parser, |status| {
            status.phase == "LIVE" && status.published_bank_slot == Some(slot)
        })
        .await;
    }
    let published: xone_domain::Snapshot = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    parser.close().await;
    http.close().await;
    let (floor, floor_cursor) = finalized_floor_tail(&broker).await;
    assert_eq!(floor.kind, "ONLINE_SCOPE_REVOKED");
    assert_eq!(floor.snapshot.reference.block, published.reference.block);
    assert_eq!(
        floor.snapshot.reference.journal_seq,
        published.reference.journal_seq + 1
    );

    let projection = finalized_floor_projection(&old.cfg.control_dsn).await;
    assert_eq!(projection["topic_name"], FINALIZED_FLOOR_TOPIC);
    assert_eq!(
        projection["journal_seq"],
        floor.snapshot.reference.journal_seq
    );

    let client = reqwest::Client::new();
    let mut rejected = Vec::new();
    let mut successor = Harness::new().await;
    configure_normal_authority(&mut successor, "finalized-floor-recovering-owner");
    configure_floor_topic(&mut successor);
    successor.cfg.config.yellowstone.get_mut("solana:localnet").unwrap().reconnect_delay_ms = 100;
    assert!(!successor.directory.0.join("state").exists());
    let parser = Parser::new(successor.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let mut previous_session = None;
    for (slot, hash, parent_hash, error) in [
        (501, blockhash(501), blockhash(500), "STREAM_FINALIZED_BANK_REGRESSION"),
        (502, blockhash(434), blockhash(501), "STREAM_FINALIZED_BANK_REGRESSION"),
        (503, blockhash(503), blockhash(434), "STREAM_FINALIZED_PARENT_CONFLICT"),
    ] {
        let connection = floor_reconnect(&mut successor, &parser).await;
        assert_ne!(previous_session.as_ref(), Some(&connection.session));
        assert_eq!(connection.request.from_slot, None);
        let mut bank = successor.manifest(&connection, slot);
        bank.bank.blockhash = hash.clone();
        bank.parent.blockhash = parent_hash.clone();
        successor.wire_parent_hash = Some(parent_hash);
        successor.save_manifest(&bank);
        successor
            .send_block_with_hash(&connection, slot, slot - 1, &hash, true)
            .await;
        wait(&parser, |status| {
            status.phase == "HEAD_FIRST_REQUIRED"
                && status.session_id == connection.session
                && status.last_error == error
        })
        .await;
        let mut denied_routes = BTreeMap::new();
        for path in ["status", "baseline", "bootstrap"] {
            let status = client
                .get(format!("{url}/internal/chains/solana:localnet/{path}"))
                .send()
                .await
                .unwrap()
                .status();
            assert_eq!(status, reqwest::StatusCode::SERVICE_UNAVAILABLE, "{path}");
            denied_routes.insert(path, status.as_u16());
        }
        let (latest, cursor) = finalized_floor_tail(&broker).await;
        assert_eq!(cursor, floor_cursor, "rejected {error} advanced Kafka");
        assert_eq!(
            xone_kafka_transport::encode_unit(&latest).unwrap(),
            xone_kafka_transport::encode_unit(&floor).unwrap(),
        );
        let current = finalized_floor_projection(&successor.cfg.control_dsn).await;
        assert!(current["writer_epoch"].as_u64().unwrap() > floor.snapshot.reference.writer_epoch);
        for key in ["canonical_epoch", "online_generation", "journal_seq", "topic_id"] {
            assert_eq!(
                current[key], projection[key],
                "rejected {error} changed PG {key}"
            );
        }
        rejected.push(json!({
            "slot": slot, "hash": hash, "error": error, "http_status": denied_routes,
            "session_id": connection.session, "kafka_offset": cursor.offset, "postgres": current,
        }));
        previous_session = Some(connection.session.clone());
    }

    successor.wire_parent_hash = None;
    let connection = floor_reconnect(&mut successor, &parser).await;
    assert_ne!(previous_session.as_ref(), Some(&connection.session));
    successor.save_manifest(&successor.manifest(&connection, 503));
    successor.send_block(&connection, 503, true).await;
    wait(&parser, |status| {
        status.phase == "LIVE" && status.published_bank_slot == Some(503)
    })
    .await;
    let recovered: xone_domain::Snapshot = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let (latest, cursor) = finalized_floor_tail(&broker).await;
    let current = finalized_floor_projection(&successor.cfg.control_dsn).await;
    assert_eq!(latest.kind, "ONLINE_BASELINE_COMMIT");
    assert_eq!(latest.snapshot, recovered);
    assert!(recovered.reference.block.extends(&floor.snapshot.reference.block));
    assert_eq!(recovered.history_gaps, published.history_gaps);
    assert!(recovered.reference.writer_epoch > floor.snapshot.reference.writer_epoch);
    assert!(recovered.reference.online_generation > floor.snapshot.reference.online_generation);
    assert_eq!(
        recovered.reference.journal_seq,
        floor.snapshot.reference.journal_seq + 1
    );
    assert_eq!(current["journal_seq"], recovered.reference.journal_seq);
    assert_eq!(current["writer_epoch"], recovered.reference.writer_epoch);
    assert_eq!(current["topic_id"], projection["topic_id"]);
    assert!(cursor.offset > floor_cursor.offset);
    println!(
        "{}",
        json!({
            "scope": "LOCAL_CONTROLLED_YELLOWSTONE_KAFKA_FINALIZED_FLOOR",
            "floor": floor.snapshot.reference, "floor_kafka_offset": floor_cursor.offset,
            "rejected": rejected, "recovered": recovered.reference,
            "recovered_session_id": connection.session,
            "recovered_kafka_offset": cursor.offset, "postgres": current,
        })
    );
    parser.close().await;
    http.close().await;
}

#[cfg(feature = "external-authority-tests")]
async fn floor_reconnect(h: &mut Harness, parser: &Parser) -> Connection {
    tokio::time::timeout(Duration::from_secs(12), h.connections.recv())
        .await
        .unwrap_or_else(|_| {
            panic!("owner did not reconnect: {:?}", parser.stream_status("solana:localnet").unwrap())
        })
        .expect("test Yellowstone server stopped")
}

#[cfg(feature = "external-authority-tests")]
const GAP_BUDGET_TOPIC: &str = "canonical.solana-localnet-gap-budget-r69.v1";

#[cfg(feature = "external-authority-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with canonical.solana-localnet-gap-budget-r69.v1"]
async fn actual_postgres_kafka_checks_history_budget_after_aligning_the_bank_floor() {
    const LIMIT: usize = 4;
    let configure = |h: &mut Harness, instance: &str| {
        let broker = configure_normal_authority(h, instance);
        h.cfg.config.journal.kafka.topics.insert(h.catalog.chain_key.clone(), GAP_BUDGET_TOPIC.into());
        broker
    };
    let mut upstream = Harness::new().await;
    let broker = configure(&mut upstream, "gap-budget-origin");
    let read_tail = || {
        let brokers = vec![broker.clone()];
        tokio::task::spawn_blocking(move || {
            let (unit, cursor) = xone_kafka_transport::tail(
                &brokers, GAP_BUDGET_TOPIC, 16 << 20, 1024, Duration::from_secs(6),
            ).unwrap();
            (unit.unwrap(), cursor)
        })
    };

    let mut stash = None;
    for slot in [100, 102, 104, 106, 107] {
        upstream.replay_floor.store(slot, Ordering::SeqCst);
        let parser = Parser::new(upstream.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let (url, http) = api(&parser).await;
        let connection = floor_reconnect(&mut upstream, &parser).await;
        if slot < 107 {
            assert_eq!(connection.request.from_slot, None);
        }
        upstream.save_manifest(&upstream.manifest(&connection, slot));
        upstream.send_block(&connection, slot, true).await;
        wait(&parser, |status| status.phase == "LIVE" && status.published_bank_slot == Some(slot)).await;
        if slot == 106 {
            let snapshot: xone_domain::Snapshot = baseline(&url).await
                .error_for_status().unwrap().json().await.unwrap();
            assert_eq!(snapshot.history_gaps.len(), LIMIT);
            stash = Some(snapshot);
        }
        parser.close().await;
        http.close().await;
    }
    let cached = stash.unwrap();
    let (floor, floor_cursor) = read_tail().await.unwrap();
    let before = finalized_floor_projection(&upstream.cfg.control_dsn).await;
    assert_eq!(floor.kind, "ONLINE_SCOPE_REVOKED");
    assert_eq!(floor.snapshot.reference.block.number_or_slot, 107);
    assert_eq!(floor.snapshot.history_gaps, cached.history_gaps);

    for slot in [109, 108] {
        let mut successor = Harness::new().await;
        configure(&mut successor, &format!("gap-budget-{slot}"));
        let stream = successor.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
        stream.max_wal_records = LIMIT;
        stream.max_replay_records = LIMIT;
        let path = successor.directory.0.join("state/solana-localnet");
        std::fs::create_dir_all(&path).unwrap();
        // Use an exact previously published snapshot as the old local owner
        // watermark. This replica has no active receipt from the old source.
        {
            let mut store = xone_solana_ingest::store::Store::open(
                &path, &cached.reference.owner_service, cached.reference.owner_assignment_version,
            ).unwrap();
            store.publish_baseline(cached.clone()).unwrap();
        }
        let parser = Parser::new(successor.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let (url, http) = api(&parser).await;
        let connection = floor_reconnect(&mut successor, &parser).await;
        assert_eq!(connection.request.from_slot, None);
        successor.save_manifest(&successor.manifest(&connection, slot));
        successor.send_block(&connection, slot, true).await;
        if slot == 109 {
            wait(&parser, |status| status.last_error == "STREAM_HISTORY_GAP_LIMIT").await;
            assert_eq!(baseline(&url).await.status(), 503);
            let (latest, cursor) = read_tail().await.unwrap();
            assert_eq!(cursor, floor_cursor);
            assert_eq!(xone_kafka_transport::encode_unit(&latest).unwrap(), xone_kafka_transport::encode_unit(&floor).unwrap());
            let after = finalized_floor_projection(&successor.cfg.control_dsn).await;
            for key in ["online_generation", "canonical_epoch", "journal_seq", "topic_id"] {
                assert_eq!(after[key], before[key]);
            }
        } else {
            wait(&parser, |status| status.phase == "LIVE" && status.published_bank_slot == Some(slot)).await;
            let live: xone_domain::Snapshot = baseline(&url).await
                .error_for_status().unwrap().json().await.unwrap();
            assert_eq!(live.history_gaps, cached.history_gaps);
            assert!(live.reference.block.extends(&floor.snapshot.reference.block));
            let (latest, cursor) = read_tail().await.unwrap();
            assert_eq!(latest.snapshot, live);
            assert!(cursor.offset > floor_cursor.offset);
            assert_eq!(live.reference.journal_seq, floor.snapshot.reference.journal_seq + 1);
            println!("{}", json!({"scope":"LOCAL_CONTROLLED_YELLOWSTONE_HISTORY_GAP_BUDGET",
                "limit":LIMIT,"cached_slot":106,"floor_slot":107,"rejected_slot":109,
                "committed_slot":slot,"committed_gaps":live.history_gaps,
                "original_cursor":floor_cursor.offset,"committed_cursor":cursor.offset}));
        }
        parser.close().await;
        http.close().await;
    }
}

#[cfg(feature = "external-authority-tests")]
const STATIC_WINDOW_FLOOR_TOPIC: &str = "canonical.solana-localnet-static-floor-r68.v1";

#[cfg(feature = "external-authority-tests")]
async fn static_window_harness(
    mut chain: xone_config::Chain,
    witness_url: &str,
    instance: &str,
) -> (Harness, String) {
    let fixture = orca_support::Fixture::new(false);
    chain.pools = vec![fixture.pool];
    let mut executable = BTreeSet::new();
    let accounts = fixture
        .accounts
        .into_iter()
        .map(|(id, account)| {
            if account.executable {
                executable.insert(id.clone());
            }
            (
                id,
                Account {
                    owner: account.owner,
                    data: account.data,
                },
            )
        })
        .collect();
    let mut h = Harness::with_accounts(chain, accounts, executable).await;
    let broker = configure_normal_authority(&mut h, instance);
    h.cfg.config.journal.kafka.topics.insert(
        h.catalog.chain_key.clone(),
        STATIC_WINDOW_FLOOR_TOPIC.into(),
    );
    let stream = h
        .cfg
        .config
        .yellowstone
        .get_mut(&h.catalog.chain_key)
        .unwrap();
    stream.finalized_witness_rpc_urls = vec![witness_url.into()];
    stream.validate().unwrap();
    (h, broker)
}

#[cfg(feature = "external-authority-tests")]
async fn send_static_window_bank(
    h: &mut Harness,
    connection: &Connection,
    slot: u64,
    seconds: u64,
    tick: i32,
    conflicting_parent: bool,
) {
    let clock = h.accounts.get_mut(orca_support::CLOCK).unwrap();
    orca_support::put64(&mut clock.data, 0, slot - 1);
    orca_support::put64(&mut clock.data, 32, seconds);
    let mut parent_accounts = h.manifest(connection, slot).parent_accounts;
    if conflicting_parent {
        let parent_clock = parent_accounts.iter_mut()
            .find(|account| account.pubkey == orca_support::CLOCK).unwrap();
        parent_clock.lamports += 1;
    }
    let clock = h.accounts.get_mut(orca_support::CLOCK).unwrap();
    orca_support::put64(&mut clock.data, 0, slot);
    let pool = &mut h.accounts.get_mut(&h.catalog.pools[0].id).unwrap().data;
    pool[81..85].copy_from_slice(&tick.to_le_bytes());
    let sqrt_price = xone_domain::orca_math::sqrt_price_from_tick(tick).unwrap();
    orca_support::put128(pool, 65, sqrt_price.to_string().parse().unwrap());
    let mut manifest = h.manifest(connection, slot);
    manifest.timestamp_ms = seconds * 1000;
    manifest.parent_accounts = parent_accounts;
    h.save_manifest(&manifest);
    h.send_block(connection, slot, true).await;
}

#[cfg(feature = "external-authority-tests")]
fn static_window_overlay(directory: &Temp) -> Option<Value> {
    let db = rocksdb::DB::open_for_read_only(
        &rocksdb::Options::default(),
        directory.0.join("state/solana-localnet"),
        false,
    )
    .unwrap();
    db.get(b"scope/discovered-cpmm/v1")
        .unwrap()
        .map(|bytes| serde_json::from_slice(&bytes).unwrap())
}

#[cfg(feature = "external-authority-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires isolated PostgreSQL and Kafka with canonical.solana-localnet-static-floor-r68.v1"]
async fn actual_postgres_kafka_stale_bank_cannot_stage_static_price_window() {
    const OUTSIDE_TICK: i32 = 12_000;
    let (chain, _) = normal_bank::archive();
    let genesis = chain.genesis_hash.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let witness_url = format!("http://{}", listener.local_addr().unwrap());
    let seen_slots = Arc::new(AtomicU64::new(0));
    let observed = seen_slots.clone();
    let handler = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let genesis = genesis.clone();
            let observed = observed.clone();
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "getGenesisHash" => json!(genesis),
                    "getSlot" => {
                        assert_eq!(request["params"][0]["commitment"], "finalized");
                        json!(503)
                    }
                    "getBlock" => {
                        let slot = request["params"][0].as_u64().unwrap();
                        assert!((501..=503).contains(&slot));
                        assert_eq!(request["params"][1]["commitment"], "finalized");
                        assert_eq!(request["params"][1]["transactionDetails"], "none");
                        observed.fetch_or(1 << (slot - 501), Ordering::Relaxed);
                        json!({"blockhash":blockhash(slot),"previousBlockhash":blockhash(slot-1),"parentSlot":slot-1})
                    }
                    _ => panic!("unexpected finalized witness RPC method"),
                };
                axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }
        }),
    );
    let witness = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let (mut owner, broker) =
        static_window_harness(chain.clone(), &witness_url, "static-floor-owner").await;
    let read_tail = || {
        let brokers = vec![broker.clone()];
        tokio::task::spawn_blocking(move || {
            xone_kafka_transport::tail(
                &brokers,
                STATIC_WINDOW_FLOOR_TOPIC,
                16 << 20,
                1024,
                Duration::from_secs(6),
            )
            .unwrap()
        })
    };
    let seconds = xone_observability::now_ms() / 1000;
    let parser = Parser::new(owner.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let connection = owner.connection().await;
    send_static_window_bank(&mut owner, &connection, 502, seconds, 0, false).await;
    wait(&parser, |status| {
        status.phase == "LIVE" && status.published_bank_slot == Some(502)
    })
    .await;
    let published: xone_domain::Snapshot = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(published.pools.len(), 1);
    assert_eq!(published.pools[0].pool_id, owner.catalog.pools[0].id);
    parser.close().await;
    http.close().await;
    let (floor, cursor) = read_tail().await.unwrap();
    let floor = floor.unwrap();
    assert_eq!(floor.kind, "ONLINE_SCOPE_REVOKED");
    assert_eq!(floor.snapshot.reference.block, published.reference.block);
    let projection = finalized_floor_projection(&owner.cfg.control_dsn).await;
    assert_eq!(projection["topic_name"], STATIC_WINDOW_FLOOR_TOPIC);
    assert_eq!(
        projection["journal_seq"],
        floor.snapshot.reference.journal_seq
    );

    let mut observed = Vec::new();
    for (slot, instance, outcome, conflicting_parent) in [
        (
            501,
            "static-floor-stale",
            "STREAM_FINALIZED_BANK_REGRESSION",
            false,
        ),
        (503, "static-floor-parent", "STREAM_FINALIZED_PARENT_STATE_CONFLICT", true),
        (503, "static-floor-valid", "AWAITING_STATIC_WINDOW", false),
    ] {
        let (mut h, _) = static_window_harness(chain.clone(), &witness_url, instance).await;
        assert!(!h.directory.0.join("state").exists());
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let (url, http) = api(&parser).await;
        let connection = h.connection().await;
        assert_eq!(connection.request.from_slot, None);
        send_static_window_bank(&mut h, &connection, slot, seconds, OUTSIDE_TICK, conflicting_parent).await;
        let stage_window = outcome == "AWAITING_STATIC_WINDOW";
        wait(&parser, |status| {
            if stage_window {
                status.phase == outcome
            } else {
                status.last_error == outcome
            }
        })
        .await;
        assert_eq!(baseline(&url).await.status(), 503);
        if stage_window {
            let waiting = finalized_floor_projection(&h.cfg.control_dsn).await;
            assert_eq!(waiting["active"], false, "empty scope holds the newly acquired lease");
        }
        parser.close().await;
        http.close().await;
        drop(parser);
        let overlay = static_window_overlay(&h.directory);
        let overlay_written = overlay.is_some();
        if !stage_window {
            assert!(
                overlay.is_none(),
                "rejected Bank wrote a static price-window overlay"
            );
        } else {
            let overlay = overlay.expect("new direct child stages the price window");
            let window = &overlay["pending_windows"][&h.catalog.pools[0].id];
            assert_eq!(window["observed_slot"], slot);
            assert_eq!(
                window["next"]["orca_whirlpool"]["tick_array_starts"],
                json!([5632, 11264, 16896])
            );
            assert_eq!(overlay["pools"], json!({}));
        }
        let (latest, current_cursor) = read_tail().await.unwrap();
        assert_eq!(current_cursor, cursor);
        assert_eq!(
            xone_kafka_transport::encode_unit(&latest.unwrap()).unwrap(),
            xone_kafka_transport::encode_unit(&floor).unwrap()
        );
        let current = finalized_floor_projection(&h.cfg.control_dsn).await;
        for key in [
            "canonical_epoch",
            "online_generation",
            "journal_seq",
            "topic_id",
        ] {
            assert_eq!(current[key], projection[key]);
        }
        observed.push(
            json!({"slot": slot, "outcome": outcome, "overlay_written": overlay_written,
            "http_status": 503, "kafka_offset": current_cursor.offset, "postgres": current}),
        );
    }
    assert_eq!(seen_slots.load(Ordering::Relaxed), 0b111);
    println!(
        "{}",
        json!({"scope": "LOCAL_CONTROLLED_YELLOWSTONE_KAFKA_STATIC_WINDOW_FLOOR",
        "finalized_floor": floor.snapshot.reference, "floor_kafka_offset": cursor.offset,
        "observed": observed})
    );
    witness.abort();
}

#[cfg(feature = "external-authority-tests")]
async fn capture_failover_source(
    cfg: &ConfigSnapshot,
    url: &str,
    manifest: &BankManifest,
    manifest_harness: &Harness,
    output: &Path,
) -> (Value, Value) {
    let snapshot: xone_domain::Snapshot = reqwest::Client::new()
        .get(format!("{url}/internal/chains/solana:localnet/baseline"))
        .bearer_auth(&cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let reference = snapshot.reference;
    assert_eq!(reference.block.number_or_slot, manifest.bank.slot);
    assert_eq!(reference.block.hash, manifest.bank.blockhash);
    let source: Value = serde_json::from_str(&snapshot.source).unwrap();
    assert_eq!(source["source_id"], manifest.source_id);
    assert_eq!(source["session_id"], manifest.session_id);
    assert_eq!(source["bank_id"], manifest.bank.bank_id);
    assert_eq!(source["finalized_witness"]["parent_slot"], manifest.parent.slot);
    assert_eq!(source["finalized_witness"]["previous_blockhash"], manifest.parent.blockhash);
    let raw_manifest = std::fs::read(manifest_harness.directory.0.join("manifests").join(format!(
        "{}-{}-{}.json",
        manifest.session_id, manifest.bank.slot, manifest.bank.bank_id,
    )))
    .unwrap();
    let captured_manifest: BankManifest = serde_json::from_slice(&raw_manifest).unwrap();
    assert_eq!(captured_manifest.version, 5);
    assert_eq!(
        source["manifest_sha256"],
        xone_domain::hash(&captured_manifest).unwrap()
    );
    std::fs::create_dir(output).unwrap();
    std::fs::write(output.join("bank-manifest.json"), raw_manifest).unwrap();

    let temporary = Temp::new();
    let settings = temporary.0.join("observer.json");
    let ref_path = temporary.0.join("reference.json");
    write_json(
        &settings,
        &json!({
            "version": 1, "postgres_dsn_file": cfg.config.control.dsn_file, "timeout_ms": 7000,
            "allow_plaintext_development": true,
            "kafka": {"brokers": cfg.config.journal.kafka.brokers, "topic": NORMAL_AUTHORITY_TOPIC,
                "security_protocol": "PLAINTEXT", "max_payload_bytes": cfg.config.journal.max_payload_bytes,
                "max_tail_records": cfg.config.journal.kafka.max_tail_records}
        }),
    );
    write_json(&ref_path, &reference);
    let observation = output.join("kafka-tip.json");
    let unit = output.join("journal-unit.pb");
    let observer =
        std::env::var_os("XONE_GO_SOURCE_EVIDENCE").expect("Go source-evidence required");
    let observation_path = observation.clone();
    let unit_path = unit.clone();
    let captured = tokio::task::spawn_blocking(move || {
        std::process::Command::new(observer)
            .args([
                "--observe-parser-checkpoint",
                "--require-tail-tip",
                "--config",
            ])
            .arg(settings)
            .arg("--reference")
            .arg(ref_path)
            .arg("--out")
            .arg(observation_path)
            .arg("--unit-out")
            .arg(unit_path)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    let safe_error = String::from_utf8_lossy(&captured.stderr);
    let safe_error = safe_error.trim();
    assert!(
        captured.status.success(),
        "Kafka checkpoint observer failed: {}",
        if safe_error.starts_with("EVIDENCE_")
            && safe_error
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b == b'_')
        {
            safe_error
        } else {
            "CHECKPOINT_COMMAND_FAILED"
        }
    );
    let kafka: Value = serde_json::from_slice(&std::fs::read(observation).unwrap()).unwrap();
    let unit_pin = hex::encode(Sha256::digest(std::fs::read(&unit).unwrap()));
    assert_eq!(kafka["scope"], "PARSER_COMMITTED_CHECKPOINT");
    match kafka["version"].as_u64() {
        Some(2) => assert!(kafka.get("commit_payload_sha256").is_none()),
        Some(3) => assert_eq!(kafka["commit_payload_sha256"], unit_pin),
        version => panic!("unexpected Kafka checkpoint version: {version:?}"),
    }
    assert_eq!(
        kafka["reference"],
        serde_json::to_value(&reference).unwrap()
    );
    assert_eq!(
        kafka["topic_sha256"],
        hex::encode(Sha256::digest(NORMAL_AUTHORITY_TOPIC.as_bytes()))
    );
    assert_eq!(kafka["partition"], 0);
    assert_eq!(kafka["unit_sha256"], unit_pin);
    assert_eq!(
        kafka["holder_sha256"],
        hex::encode(Sha256::digest(cfg.config.control.instance_id.as_bytes()))
    );
    assert!(kafka["begin_offset"].as_u64().unwrap() < kafka["next_offset"].as_u64().unwrap());

    let reader =
        std::env::var_os("XONE_SOURCE_EVIDENCE_RUST").expect("Rust source-evidence required");
    let verified = tokio::task::spawn_blocking(move || {
        std::process::Command::new(reader)
            .arg("--verify-committed-stream-source")
            .arg(unit)
            .arg("--expected-unit-sha256")
            .arg(unit_pin)
            .output()
            .unwrap()
    })
    .await
    .unwrap();
    assert!(
        verified.status.success(),
        "Rust committed stream-source reader rejected the Kafka unit"
    );
    let projection: Value = serde_json::from_slice(&verified.stdout).unwrap();
    assert_eq!(projection["scope"], "SOLANA_COMMITTED_STREAM_SOURCE");
    assert_eq!(projection["version"], 1);
    for field in ["reference", "unit_kind", "unit_sha256"] {
        assert_eq!(projection[field], kafka[field], "Kafka projection {field}");
    }
    for (field, value) in projection["source"].as_object().unwrap() {
        assert_eq!(value, &source[field], "normal owner source {field}");
    }
    assert!(projection["source"]["bank_account_state"].is_object());
    std::fs::write(output.join("committed-stream-source.json"), verified.stdout).unwrap();
    (kafka, projection)
}

#[cfg(feature = "external-authority-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires disposable PG/Kafka and explicit Go/Rust evidence binaries and output"]
async fn actual_postgres_kafka_failover_commits_verified_stream_source() {
    let output = PathBuf::from(
        std::env::var_os("XONE_FAILOVER_EVIDENCE_OUTPUT")
            .expect("isolated evidence output required"),
    );
    assert!(output.is_dir() && std::fs::read_dir(&output).unwrap().next().is_none());
    let mut primary = Harness::new().await;
    let mut backup = Harness::new().await;
    configure_normal_authority(&mut primary, "controlled-yellowstone-failover");
    primary.cfg.token = "controlled-native-failover-evidence".into();
    let block_time = xone_observability::now_ms() / 1_000;
    let witness = native_failover::Witness::start(primary.catalog.genesis_hash.clone(), block_time).await;
    let mut source = backup.cfg.config.yellowstone["solana:localnet"].primary_source();
    source.source_id = "backup-geyser".into();
    let cfg = primary
        .cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap();
    assert_ne!(cfg.endpoint, source.endpoint);
    let endpoints = BTreeMap::from([
        (
            cfg.source_id.clone(),
            hex::encode(Sha256::digest(cfg.endpoint.as_bytes())),
        ),
        (
            source.source_id.clone(),
            hex::encode(Sha256::digest(source.endpoint.as_bytes())),
        ),
    ]);
    cfg.failover_sources.push(source);
    cfg.max_stream_slots = 6;
    cfg.require_native_receipt_details_witness = true;
    cfg.finalized_witness_rpc_urls = vec![witness.endpoint().into()];
    native_failover::export_sources(&primary, &output);

    let parser = Parser::new(primary.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let first = primary.connection().await;
    let mut primary_captures = Vec::new();
    for slot in [100, 101] {
        let manifest = native_failover::manifest(&primary, &first, "public-geyser", slot, block_time);
        primary.save_manifest(&manifest);
        primary.send_block(&first, slot, true).await;
        wait(&parser, |s| {
            s.phase == "LIVE" && s.published_bank_slot == Some(slot)
        })
        .await;
        primary_captures.push(capture_failover_source(
            &primary.cfg, &url, &manifest, &primary, &output.join(format!("primary-{slot}")),
        ).await);
    }
    let [(primary_first, _), (mut previous, first_proof)]: [(Value, Value); 2] = primary_captures.try_into().unwrap();
    let primary_terminal = previous["reference"].clone();

    primary.replay_floor.store(105, Ordering::SeqCst);
    backup.replay_floor.store(102, Ordering::SeqCst);
    drop(first);
    let connection = backup.connection().await;
    assert_eq!(connection.request.from_slot, Some(102));
    assert!(primary.connections.try_recv().is_err());
    let client = reqwest::Client::new();
    let root = format!("{url}/internal/chains/solana:localnet");
    let rejected = client.get(format!("{root}/baseline")).bearer_auth(&primary.cfg.token)
        .send().await.unwrap().status();
    assert_eq!(rejected, reqwest::StatusCode::SERVICE_UNAVAILABLE);
    let mut proofs = vec![first_proof];
    for slot in [102, 103] {
        let manifest = native_failover::manifest(&backup, &connection, "backup-geyser", slot, block_time);
        backup.save_manifest(&manifest);
        backup.send_block(&connection, slot, true).await;
        wait(&parser, |s| {
            s.phase == "LIVE" && s.published_bank_slot == Some(slot)
        })
        .await;
        let (kafka, proof) = capture_failover_source(
            &primary.cfg,
            &url,
            &manifest,
            &backup,
            &output.join(format!("backup-{slot}")),
        )
        .await;
        assert_eq!(kafka["topic_id"], previous["topic_id"]);
        assert_eq!(kafka["holder_sha256"], previous["holder_sha256"]);
        let writer = kafka["reference"]["writer_epoch"].as_u64().unwrap();
        let previous_writer = previous["reference"]["writer_epoch"].as_u64().unwrap();
        if slot == 102 {
            assert!(writer > previous_writer);
        } else {
            assert_eq!(writer, previous_writer);
            assert_eq!(
                kafka["reference"]["journal_seq"].as_u64().unwrap(),
                previous["reference"]["journal_seq"].as_u64().unwrap() + 1
            );
        }
        assert_eq!(
            kafka["reference"]["block"]["parent_hash"],
            previous["reference"]["block"]["hash"]
        );
        assert!(
            kafka["reference"]["journal_seq"].as_u64().unwrap()
                > previous["reference"]["journal_seq"].as_u64().unwrap()
        );
        assert!(
            kafka["begin_offset"].as_u64().unwrap() >= previous["next_offset"].as_u64().unwrap()
        );
        previous = kafka;
        proofs.push(proof);
    }
    let status = parser.stream_status("solana:localnet").unwrap();
    assert!(status.replay_sufficient);
    assert_eq!(status.source_switches, 1);
    assert_eq!(status.source_id, "backup-geyser");

    // Move the latest pair past 102–103 before reading both exact pairs via the new writer.
    let advanced_slot = 104;
    backup.save_manifest(&native_failover::manifest(&backup, &connection, "backup-geyser", advanced_slot, block_time));
    backup.send_block(&connection, advanced_slot, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(advanced_slot)).await;
    let pair_url = format!("{root}/native-bank-pair");
    let latest: Value = client.get(&pair_url).bearer_auth(&primary.cfg.token)
        .send().await.unwrap().error_for_status().unwrap().json().await.unwrap();
    assert_eq!(latest["observations"][1]["snapshot_ref"]["block"]["number_or_slot"], advanced_slot);
    for (role, first, last) in [
        ("primary", &primary_first["reference"], &primary_terminal),
        ("backup", &proofs[1]["reference"], &proofs[2]["reference"]),
    ] {
        let ending = last["journal_seq"].as_u64().unwrap();
        let response = client.get(format!("{pair_url}?ending={ending}")).bearer_auth(&primary.cfg.token)
            .send().await.unwrap().error_for_status().unwrap().bytes().await.unwrap();
        let pair: Value = serde_json::from_slice(&response).unwrap();
        assert_eq!(&pair["observations"][0]["snapshot_ref"], first);
        assert_eq!(&pair["observations"][1]["snapshot_ref"], last);
        std::fs::write(output.join(format!("{role}-pair.json")), response).unwrap();
    }

    // The sixth witnessed Bank rotates the segment through the normal WAL path.
    let terminal = native_failover::LAST_SLOT;
    backup.save_manifest(&native_failover::manifest(&backup, &connection, "backup-geyser", terminal, block_time));
    backup.send_block(&connection, terminal, true).await;
    let next = backup.connection().await;
    assert_eq!(next.request.from_slot, Some(terminal + 1));
    native_failover::export_archives(&primary, &url, &output).await;
    write_json(
        &output.join("source-failover.json"),
        &json!({
            "scope": "LOCAL_CONTROLLED_YELLOWSTONE_FAILOVER_PG_KAFKA",
            "source_endpoints_sha256": endpoints, "withdrawn_http_status": rejected.as_u16(),
            "topic_id": previous["topic_id"], "projections": proofs,
        }),
    );
    parser.close().await;
    http.close().await;
    witness.export(&output.join("finalized-rpc.json")).await;
}

/// The isolated PG/Kafka runner enables this explicitly. Missing infrastructure
/// fails this test; ordinary unit runs do not claim external authority coverage.
#[cfg(feature = "external-authority-tests")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn actual_postgres_kafka_scope_publish_revoke_restart_and_fence() {
    let mut h = Harness::new().await;
    let broker = configure_normal_authority(&mut h, "normal-yellowstone-authority");

    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let (url, http) = api(&parser).await;
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let first: xone_domain::Snapshot = baseline(&url).await.json().await.unwrap();
    let first_ref = first.reference.clone();
    assert!(first_ref.writer_epoch > 0);
    assert!(first_ref.online_generation > 0);
    let brokers = vec![broker.clone()];
    let (unit, cursor) = tokio::task::spawn_blocking(move || {
        xone_kafka_transport::tail(
            &brokers,
            "canonical.solana-localnet.v1",
            16 << 20,
            1024,
            Duration::from_secs(6),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(unit.unwrap().snapshot.reference, first_ref);
    assert!(cursor.offset > 0);

    drop(c);
    let c2 = h.connection().await;
    assert!(!baseline(&url).await.status().is_success());
    let brokers = vec![broker.clone()];
    let older_sequence = first_ref.journal_seq;
    let (unit, matched) = tokio::task::spawn_blocking(move || {
        xone_kafka_transport::tail_with_sequence(
            &brokers,
            "canonical.solana-localnet.v1",
            16 << 20,
            1024,
            Duration::from_secs(6),
            Some(older_sequence),
        )
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(unit.unwrap().kind, "ONLINE_SCOPE_REVOKED");
    let matched = matched.expect("committed baseline precedes the latest revocation");
    assert_eq!(matched.unit.snapshot.reference, first_ref);
    assert_eq!(matched.cursor, cursor);
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c2);

    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c3 = h.connection().await;
    assert_eq!(c3.request.from_slot, None);
    let (url, http) = api(&parser).await;
    assert!(!baseline(&url).await.status().is_success());
    h.save_manifest(&h.manifest(&c3, 130));
    h.send_block(&c3, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let second: xone_domain::Snapshot = baseline(&url).await.json().await.unwrap();
    assert!(second.reference.writer_epoch > first_ref.writer_epoch);
    assert!(second.reference.online_generation > first_ref.online_generation);
    assert_eq!(second.reference.block.number_or_slot, 130);

    let secret = h.cfg.control_secret_path();
    let pg = xone_control::Postgres::open(
        &h.cfg.control_dsn,
        h.cfg.config.control.allow_plaintext_development,
        secret.parent().unwrap(),
    )
    .await
    .unwrap();
    let lease = xone_control::Lease {
        chain: "solana:localnet".into(),
        owner_service: second.reference.owner_service.clone(),
        assignment: second.reference.owner_assignment_version,
        holder: h.cfg.config.control.instance_id.clone(),
        writer_epoch: second.reference.writer_epoch,
        generation: second.reference.online_generation,
        canonical_epoch: second.reference.canonical_epoch,
        journal_seq: second.reference.journal_seq,
        expires_ms: 0,
    };
    pg.release(&lease).await.unwrap();
    parser.tick().await;
    assert!(
        !baseline(&url).await.status().is_success(),
        "expired PG authority must withdraw current scope"
    );
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c3);

    // Slot gaps model 0.4-second Solana slots. They do not claim that this
    // process actually waited a month; stale-time cases are separate tests.
    let mut previous = second.reference;
    let mut current_slot = 130;
    for (hours, empty_owner) in [(1u64, false), (24, false), (720, false), (720, true)] {
        if empty_owner {
            let owner = h.directory.0.join("state/solana-localnet");
            assert!(
                owner.is_dir(),
                "empty-owner experiment requires an existing owner DB"
            );
            std::fs::remove_dir_all(owner).unwrap();
        }
        current_slot += hours * 9000;
        let started = std::time::Instant::now();
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let connection = h.connection().await;
        assert_eq!(
            connection.request.from_slot, None,
            "long-gap restart must use HEAD_FIRST"
        );
        let (url, http) = api(&parser).await;
        assert!(!baseline(&url).await.status().is_success());
        h.save_manifest(&h.manifest(&connection, current_slot));
        h.send_block(&connection, current_slot, true).await;
        wait(&parser, |status| status.phase == "LIVE").await;
        let restored: xone_domain::Snapshot = baseline(&url).await.json().await.unwrap();
        assert_eq!(restored.reference.block.number_or_slot, current_slot);
        assert!(restored.reference.writer_epoch > previous.writer_epoch);
        assert!(restored.reference.online_generation > previous.online_generation);
        assert_eq!(restored.pools.len(), 1);
        println!(
            "{}",
            json!({"recovery_case": {
                "equivalent_offline_hours": hours, "empty_owner_kv": empty_owner,
                "current_slot": current_slot, "first_qualified_scope_ms": started.elapsed().as_millis(),
                "online_generation": restored.reference.online_generation,
                "source_frames_sent": 2, "resume_from_slot": connection.request.from_slot,
                "wallclock_downtime_simulated": false
            }})
        );
        previous = restored.reference;
        parser.close().await;
        http.close().await;
        drop(parser);
        drop(connection);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn terminal_audit_jobs_do_not_block_two_budgeted_wal_rotations() {
    let mut h = Harness::new().await;
    let cfg = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    cfg.max_wal_records = 8;
    cfg.max_replay_records = 4;
    cfg.archive_retention =
        Some(serde_json::from_value(json!({"max_segments":1,"max_bytes":8388608})).unwrap());
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    for slot in 100..=103 {
        let m = h.manifest(&c, slot);
        h.save_manifest(&m);
        h.send_block(&c, slot, true).await;
        wait(&parser, |s| s.committed_cursor >= (slot - 99) * 2).await;
    }
    let next = h.connection().await;
    assert_eq!(next.request.from_slot, Some(104));
    h.save_manifest(&h.manifest(&next, 104));
    h.send_block(&next, 104, true).await;
    wait(&parser, |s| s.session_committed && s.published_bank_slot == Some(104)).await;
    // Retain a well-formed frame outside the Bank ranges so the next segment
    // reaches its record budget after 106. A clean disconnect allows replay.
    next.send.send(Ok(bytes(6, &[]))).await.unwrap();
    wait(&parser, |s| s.captured_cursor == 3).await;
    let old_session = next.session.clone();
    drop(next);
    let recovered = h.connection().await;
    assert_eq!(recovered.request.from_slot, Some(105));
    recovered.send.send(Ok(bytes(6, &[]))).await.unwrap();
    for slot in 105..=106 {
        let mut m = h.manifest(&recovered, slot);
        if slot == 105 {
            m.version = 2;
            m.native_writes = m
                .parent_accounts
                .iter()
                .cloned()
                .map(|mut row| {
                    row.write_slot = m.bank.slot;
                    row.write_bank_id = m.bank.bank_id;
                    row.write_version = slot - 98;
                    row
                })
                .collect();
        }
        h.save_manifest(&m);
        h.send_block(&recovered, slot, true).await;
        wait(&parser, |s| s.committed_cursor >= 4 + (slot - 104) * 2).await;
    }
    let third = h.connection().await;
    assert_ne!(third.session, recovered.session);
    assert_eq!(third.request.from_slot, Some(107));
    assert_ne!(
        parser.stream_status("solana:localnet").unwrap().last_error,
        "WAL_SEGMENT_REFERENCES_PROTECTED"
    );
    println!(
        "Budgeted second rotation status: {:?}",
        parser.stream_status("solana:localnet").unwrap()
    );
    let archives = h
        .directory
        .0
        .join("state/yellowstone/solana-localnet.archives");
    let mut segments = std::fs::read_dir(archives).unwrap();
    let segment = segments.next().unwrap().unwrap().path();
    assert!(segments.next().is_none());
    let (url, http) = api(&parser).await;
    let m = h.manifest(&third, 107);
    h.save_manifest(&m);
    h.send_block(&third, 107, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.close().await;
    drop(parser);
    drop(c);
    let recovered_session = recovered.session.clone();
    drop(recovered);
    drop(third);

    let manifest: Value =
        serde_json::from_slice(&std::fs::read(segment.join("OWNER_SEGMENT.json")).unwrap())
            .unwrap();
    let checksum = manifest["checksum"].as_str().unwrap();
    for native in manifest["native_refs"].as_array().unwrap() {
        assert_eq!(native["pool_ids"], json!([h.catalog.pools[0].id]));
    }
    let archive_files = || {
        [segment.clone(), segment.join("NATIVE_MANIFESTS")]
            .into_iter()
            .flat_map(|path| std::fs::read_dir(path).unwrap())
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file())
            .map(|path| {
                let hash = Sha256::digest(std::fs::read(&path).unwrap());
                (path, hash)
            })
            .collect::<BTreeMap<_, _>>()
    };
    let original = archive_files();
    let report = verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum).unwrap();
    assert_eq!(report["evidence_only"], true);
    assert_eq!(report["verified_frames"], 8);
    assert_eq!(report["frames_outside_assembled_ranges"], 2);
    let banks = report["banks"].as_array().unwrap();
    let slots: Vec<_> = banks
        .iter()
        .map(|bank| bank["bank"]["slot"].as_u64().unwrap())
        .collect();
    assert_eq!(slots, vec![104, 105, 106]);
    assert_eq!(banks[0]["manifest_version"], 1);
    assert_eq!(banks[1]["manifest_version"], 2);
    assert_eq!(banks[1]["account_version_count"], h.accounts.len());
    assert_eq!(banks[0]["session_id"], old_session);
    assert_eq!(banks[1]["session_id"], recovered_session);
    assert_eq!(banks[0]["wal_generation"], 1);
    assert_eq!(banks[1]["wal_generation"], 2);
    assert_eq!(banks[2]["cursor"], manifest["commit"]["cursor"]);
    assert_eq!(banks[2]["blockhash"], manifest["commit"]["blockhash"]);
    assert_eq!(banks[2]["session_id"], manifest["commit"]["session_id"]);
    let selected_hash = banks[1]["blockhash"].as_str().unwrap();
    let historical = verify_archived_bank(
        &h.cfg,
        "solana:localnet",
        &segment,
        checksum,
        105,
        selected_hash,
    )
    .unwrap();
    let evidence = &historical["bank_evidence"];
    let selected = &evidence["selected"];
    assert_eq!(selected["bank"]["slot"], 105);
    assert_eq!(selected["block"]["hash"], selected_hash);
    assert_eq!(
        selected["block"]["parent_hash"],
        banks[1]["parent_blockhash"]
    );
    assert_eq!(selected["manifest_sha256"], banks[1]["manifest_sha256"]);
    assert_eq!(selected["cursor"], banks[1]["cursor"]);
    assert_eq!(
        selected["accounts"].as_object().unwrap().len(),
        h.accounts.len()
    );
    for (id, account) in &h.accounts {
        let saved = &selected["accounts"][id];
        let data = &saved["account"];
        assert_eq!(saved["write_bank"], selected["bank"]);
        assert_eq!(saved["write_version"], 7);
        assert_eq!(saved["is_startup"], false);
        assert!(saved["transaction_signature"].is_null());
        assert_eq!(data["owner"], account.owner);
        assert_eq!(
            data["data"],
            json!([STANDARD.encode(&account.data), "base64"])
        );
        assert_eq!(data["executable"], h.executable_accounts.contains(id));
    }
    assert!(!selected["pools"].as_array().unwrap().is_empty());
    assert!(selected.get("snapshot").is_none());
    assert_eq!(
        historical["bank_evidence_sha256"],
        xone_domain::hash(evidence).unwrap()
    );
    // The normal service can read a sealed Bank before recovering its current scope.
    let mut read_config = h.cfg.clone();
    read_config.token = "test-native-bank-read".into();
    let retained_reader = Parser::new(read_config).unwrap();
    let (retained_url, retained_http) = api(&retained_reader).await;
    let segment_id = segment.file_name().and_then(|name| name.to_str()).unwrap();
    let prefix = format!("{retained_url}/internal/chains/solana:localnet/history-native-bank");
    let endpoint = format!("{prefix}/{segment_id}/{checksum}/105/{selected_hash}");
    let client = reqwest::Client::new();
    assert_eq!(
        client.get(&endpoint).send().await.unwrap().status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let fetched = client.get(&endpoint).bearer_auth("test-native-bank-read").send().await.unwrap();
    assert!(fetched.status().is_success());
    assert_eq!(fetched.json::<Value>().await.unwrap(), historical);
    let pair_prefix = format!("{retained_url}/internal/chains/solana:localnet/history-native-bank-pair/{segment_id}/{checksum}");
    let earlier_hash = banks[0]["blockhash"].as_str().unwrap();
    let last_hash = banks[2]["blockhash"].as_str().unwrap();
    let first = verify_archived_bank(&h.cfg, "solana:localnet", &segment, checksum, 104, earlier_hash).unwrap();
    let pair_url = format!("{pair_prefix}/104/{earlier_hash}/105/{selected_hash}");
    assert_eq!(client.get(&pair_url).send().await.unwrap().status(), reqwest::StatusCode::UNAUTHORIZED);
    let pair = client.get(&pair_url).bearer_auth("test-native-bank-read").send().await.unwrap();
    assert_eq!(pair.status(), reqwest::StatusCode::OK);
    let reports = pair.json::<Vec<Value>>().await.unwrap();
    assert_eq!(reports.len(), 2);
    assert_eq!(reports[0], first);
    assert_eq!(reports[1], historical);
    for (url, expected) in [
        (format!("{prefix}/{segment_id}/{checksum}/104/{selected_hash}"), reqwest::StatusCode::NOT_FOUND),
        (format!("{prefix}/{segment_id}/{}/105/{selected_hash}", "0".repeat(64)), reqwest::StatusCode::CONFLICT),
        (format!("{prefix}/invalid%20segment/{checksum}/105/{selected_hash}"), reqwest::StatusCode::BAD_REQUEST),
        (format!("{pair_prefix}/104/{earlier_hash}/106/{last_hash}"), reqwest::StatusCode::CONFLICT),
        (format!("{pair_prefix}/106/{last_hash}/105/{selected_hash}"), reqwest::StatusCode::BAD_REQUEST),
        (format!("{pair_prefix}/104/{earlier_hash}/106/{selected_hash}"), reqwest::StatusCode::NOT_FOUND),
    ] {
        assert_eq!(
            client.get(url).bearer_auth("test-native-bank-read").send().await.unwrap().status(),
            expected
        );
    }
    retained_http.close().await;
    retained_reader.close().await;
    drop(retained_reader);
    assert_eq!(
        verify_archived_bank(
            &h.cfg,
            "solana:localnet",
            &segment,
            checksum,
            104,
            selected_hash
        )
        .unwrap_err()
        .0,
        "WAL_ARCHIVED_BANK_NOT_FOUND"
    );
    if let Some(binary) = std::env::var_os("XONE_SOURCE_EVIDENCE_RUST") {
        let config = h.directory.0.join("archive-audit.json");
        write_json(&config, &h.cfg.config);
        let output = std::process::Command::new(&binary)
            .args(["--verify-segment", "--config"])
            .arg(&config)
            .args(["--chain", "solana:localnet", "--segment"])
            .arg(&segment)
            .args(["--checksum", checksum])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "offline command failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            report
        );
        let output = std::process::Command::new(&binary)
            .args(["--verify-segment", "--config"])
            .arg(&config)
            .args(["--chain", "solana:localnet", "--segment"])
            .arg(&segment)
            .args([
                "--checksum",
                checksum,
                "--bank",
                "105",
                "--blockhash",
                selected_hash,
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(
            serde_json::from_slice::<Value>(&output.stdout).unwrap(),
            historical
        );
        let output = std::process::Command::new(binary)
            .args(["--verify-bank-pair", "--config"])
            .arg(&config)
            .args(["--chain", "solana:localnet", "--first"])
            .arg(&segment)
            .args([checksum, "104", earlier_hash, "--second"])
            .arg(&segment)
            .args([checksum, "105", selected_hash])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "offline pair failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(
            serde_json::from_slice::<Vec<Value>>(&output.stdout).unwrap(),
            reports
        );
    }
    assert_eq!(
        archive_files(),
        original,
        "offline verification writes to the archive"
    );
    assert_eq!(
        verify_archived_segment(&h.cfg, "solana:localnet", &segment, &"0".repeat(64))
            .unwrap_err()
            .0,
        "WAL_SEGMENT_EXPECTED_CHECKSUM"
    );
    let owner_manifest = segment.join("OWNER_SEGMENT.json");
    let original_owner_manifest = std::fs::read(&owner_manifest).unwrap();
    let mut wrong_bank = manifest.clone();
    wrong_bank["checksum"] = json!("");
    wrong_bank["commit"]["bank"]["bank_id"] = json!(12345);
    let wrong_bank_checksum = xone_domain::hash(&wrong_bank).unwrap();
    wrong_bank["checksum"] = json!(wrong_bank_checksum);
    write_json(&owner_manifest, &wrong_bank);
    assert_eq!(
        verify_archived_segment(&h.cfg, "solana:localnet", &segment, &wrong_bank_checksum)
            .unwrap_err()
            .0,
        "WAL_SEGMENT_TERMINAL_BANK"
    );
    std::fs::write(&owner_manifest, original_owner_manifest).unwrap();
    let sidecar = segment
        .join("NATIVE_MANIFESTS")
        .join(manifest["native_refs"][0]["filename"].as_str().unwrap());
    let body = std::fs::read(&sidecar).unwrap();
    let mut altered: BankManifest = serde_json::from_slice(&body).unwrap();
    altered.timestamp_ms += 1;
    write_json(&sidecar, &altered);
    assert_eq!(
        verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum)
            .unwrap_err()
            .0,
        "WAL_NATIVE_MANIFEST_DIGEST"
    );
    std::fs::remove_file(sidecar).unwrap();
    assert_eq!(
        verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum)
            .unwrap_err()
            .0,
        "WAL_NATIVE_MANIFEST_INVENTORY"
    );
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn unrequested_missing_dependency_does_not_block_boot_subset() {
    let mut h = Harness::new().await;
    let mut pool = h.catalog.pools[0].clone();
    let old = pool.id.clone();
    let id = bs58::encode([42u8; 32]).into_string();
    pool.id = id.clone();
    pool.accounts[0] = id.clone();
    let a = &h.accounts[&old];
    h.accounts.insert(
        id.clone(),
        Account {
            owner: a.owner.clone(),
            data: a.data.clone(),
        },
    );
    h.catalog.pools.push(pool);
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    let mut m = h.manifest(&c, 100);
    m.parent_accounts.retain(|a| a.pubkey != id);
    m.final_versions.retain(|a| a.pubkey != id);
    m.expected_account_updates -= 1;
    h.save_manifest(&m);
    h.accounts.remove(&id);
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| {
        s.phase == "LIVE" || s.last_error == "BANK_SCOPE_INCOMPLETE"
    })
    .await;
    assert_eq!(
        parser.stream_status("solana:localnet").unwrap().phase,
        "LIVE",
        "unrequested dependency must not gate target"
    );
    let (url, http) = api(&parser).await;
    let reply = baseline(&url).await;
    assert!(reply.status().is_success());
    let body: Value = reply.json().await.unwrap();
    assert_eq!(body["pools"].as_array().unwrap().len(), 1);
    http.close().await;
    println!(
        "Requested subset status: {:?}",
        parser.stream_status("solana:localnet").unwrap()
    );
    parser.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn v2_target_proof_projects_native_count_and_replays_scope_expansion() {
    let mut h = Harness::new().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let witness_url = format!("http://{}", listener.local_addr().unwrap());
    let genesis = h.catalog.genesis_hash.clone();
    let handler = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            let genesis = genesis.clone();
            async move {
                let result = match request["method"].as_str().unwrap() {
                    "getGenesisHash" => json!(genesis),
                    "getSlot" => {
                        assert_eq!(request["params"][0]["commitment"], "finalized");
                        json!(105)
                    }
                    "getBlock" => {
                        let slot = request["params"][0].as_u64().unwrap();
                        assert!((100..=105).contains(&slot));
                        assert_eq!(request["params"][1]["commitment"], "finalized");
                        assert_eq!(request["params"][1]["transactionDetails"], "none");
                        json!({"blockhash":blockhash(slot),"previousBlockhash":blockhash(slot - 1),
                            "parentSlot":slot - 1})
                    }
                    _ => panic!("unexpected finalized witness RPC request {request}"),
                };
                axum::Json(json!({"jsonrpc":"2.0","id":request["id"],"result":result}))
            }
        }),
    );
    let witness_server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let token = "test-scope-handoff";
    h.cfg.token = token.into();
    let stream = h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap();
    stream.finalized_witness_rpc_urls = vec![witness_url.clone()];
    stream.connect_timeout_ms = 2_000;
    stream.idle_timeout_ms = 3_000;
    stream.max_wal_records = 13;
    stream.max_replay_records = 8;
    let mut pool = h.catalog.pools[0].clone();
    let old = pool.id.clone();
    let id = bs58::encode([42u8; 32]).into_string();
    pool.id = id.clone();
    pool.accounts[0] = id.clone();
    let a = &h.accounts[&old];
    h.accounts.insert(
        id.clone(),
        Account {
            owner: a.owner.clone(),
            data: a.data.clone(),
        },
    );
    h.catalog.pools.push(pool);
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let mut c = h.connection().await;
    let request: Value = serde_json::from_slice(
        &std::fs::read(
            h.directory
                .0
                .join("manifests")
                .join(format!("{}.request", c.session)),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        !request["scope_accounts"]
            .as_array()
            .unwrap()
            .contains(&json!(id)),
        "native request must use target scope"
    );
    let native_manifest = |h: &Harness, connection: &Connection, slot| {
        let mut manifest = h.manifest(connection, slot);
        manifest.version = 2;
        for account in &mut manifest.parent_accounts {
            if let Some(previous) = h.wire_versions.get(&account.pubkey) {
                account.write_version = *previous;
            }
        }
        manifest.native_writes = manifest
            .parent_accounts
            .iter()
            .cloned()
            .map(|mut account| {
                account.write_slot = manifest.bank.slot;
                account.write_bank_id = manifest.bank.bank_id;
                account.write_version += 1;
                account
            })
            .collect();
        for (final_version, row) in manifest.final_versions.iter_mut().zip(&manifest.native_writes) {
            final_version.write_version = row.write_version;
            final_version.account_sha256 = hex::encode(account_fingerprint(&row.account().unwrap()));
        }
        manifest
    };
    let mut m = native_manifest(&h, &c, 100);
    let mut repeated = m
        .native_writes
        .iter()
        .find(|a| a.pubkey == old)
        .unwrap()
        .clone();
    repeated.write_version = 3;
    let account = repeated.account().unwrap();
    let f = m
        .final_versions
        .iter_mut()
        .find(|f| f.pubkey == old)
        .unwrap();
    f.write_version = 3;
    f.account_sha256 = account_fingerprint(&account)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    m.native_writes.push(repeated);
    m.expected_account_updates = m.native_writes.len() as u64;
    // The optional pool lacks both its parent and final account proofs. Its
    // native write must not alter the exact count for the requested scope.
    m.parent_accounts.retain(|a| a.pubkey != id);
    m.final_versions.retain(|a| a.pubkey != id);
    h.wire_versions.insert(old.clone(), 3);
    h.save_manifest(&m);
    let extra = h.accounts.remove(&id).unwrap();
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;

    // The raw predecessor proves a wider scope than the owner committed.
    // Offline replay must project it using the previous owner's catalog.
    h.accounts.insert(id.clone(), extra);
    let old_bank = native_manifest(&h, &c, 101);
    let extra = h.accounts.remove(&id).unwrap();
    h.wire_versions.insert(old.clone(), 4);
    h.save_manifest(&old_bank);
    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    let (url, http) = api(&parser).await;
    let client = reqwest::Client::new();
    let chain_url = format!("{url}/internal/chains/solana:localnet");
    let read_baseline = || {
        client
            .get(format!("{chain_url}/baseline"))
            .bearer_auth(token)
            .send()
    };
    let handoff_url = |after| format!("{chain_url}/scope-handoff?after={after}");
    let before: Value = read_baseline().await.unwrap().json().await.unwrap();
    assert_eq!(before["pools"].as_array().unwrap().len(), 1);
    // The HTTP observer started after both ordinary Banks had been published.
    let pair_url = format!("{chain_url}/native-bank-pair");
    assert_eq!(client.get(&pair_url).send().await.unwrap().status(), 401);
    let pair: Value = client
        .get(&pair_url)
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        pair["observations"][0]["snapshot_ref"]["block"]["number_or_slot"],
        100
    );
    assert_eq!(pair["observations"][1]["snapshot_ref"], before["reference"]);
    let ending = before["reference"]["journal_seq"].as_u64().unwrap();
    let selected: Value = client
        .get(format!("{pair_url}?ending={ending}"))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(selected, pair);
    let missing: Value = client
        .get(format!("{pair_url}?ending={}", ending + 1))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(missing.is_null());
    for invalid in ["", "1", "-1", "18446744073709551616"] {
        let response = client
            .get(format!("{pair_url}?ending={invalid}"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 400);
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["error"], "INVALID_CURSOR");
    }
    for index in 0..2 {
        let observation = &pair["observations"][index];
        let record = &pair["journal"][index];
        assert_eq!(record["reference"], observation["snapshot_ref"]);
        assert_eq!(record["kind"], "ONLINE_BASELINE_COMMIT");
        assert_eq!(
            observation["owner_source"]["finalized_witness"]["slot"],
            100 + index
        );
    }
    let before_source: Value = serde_json::from_str(before["source"].as_str().unwrap()).unwrap();
    let lineage_fields = [
        "proto_commit",
        "manifest_bytes",
        "catalog_revision",
        "bank_account_state",
    ];
    for field in lineage_fields {
        assert!(!pair["observations"][0]["owner_source"][field].is_null());
        assert!(!before_source[field].is_null());
        assert_eq!(
            pair["observations"][1]["owner_source"][field], before_source[field],
            "{field}"
        );
    }
    let reply = client
        .post(format!("{chain_url}/ensure-pool-scope"))
        .bearer_auth(token)
        .json(&json!({"pool_ids":[id],"expected_online_generation":before["reference"]["online_generation"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        reply.status(),
        503,
        "a smaller certified bank cannot invent the new pool"
    );
    c.send.send(Ok(bytes(6, &[]))).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), c.client_requests.recv())
            .await
            .unwrap()
            .unwrap(),
        vec![0x4a, 0x02, 0x08, 0x01]
    );
    let mut candidate = h.connection().await;
    assert_ne!(c.session, candidate.session);
    assert_eq!(candidate.request.from_slot, Some(102));
    let request: Value = serde_json::from_slice(
        &std::fs::read(
            h.directory
                .0
                .join("manifests")
                .join(format!("{}.request", candidate.session)),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(request["scope_accounts"]
        .as_array()
        .unwrap()
        .contains(&json!(id)));
    assert!(request["scope_accounts"]
        .as_array()
        .unwrap()
        .contains(&json!(old)));
    h.accounts.insert(id.clone(), extra);
    h.wire_versions.clear();
    let stale_proof = native_manifest(&h, &candidate, 102);
    let mut old_session_proof = stale_proof.clone();
    old_session_proof.session_id.clone_from(&c.session);
    h.save_manifest(&old_session_proof);
    h.send_block(&candidate, 102, true).await;
    // A candidate ping confirms that the session received both Bank frames.
    // Its responses grant no owner or WAL publication authority.
    candidate.send.send(Ok(bytes(6, &[]))).await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), candidate.client_requests.recv())
            .await
            .unwrap()
            .unwrap(),
        vec![0x4a, 0x02, 0x08, 0x01]
    );
    wait(&parser, |s| {
        s.pending_scope_session.as_deref() == Some(candidate.session.as_str())
            && s.phase == "LIVE"
            && s.session_id == c.session
            && s.published_bank_slot == Some(101)
    })
    .await;
    let pending: Value = read_baseline()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pending["reference"], before["reference"]);
    assert_eq!(pending["pools"], before["pools"]);
    assert_eq!(pending["pools"][0]["pool_id"], old);
    let pending_new_pool = client
        .post(format!("{chain_url}/ensure-pool-scope"))
        .bearer_auth(token)
        .json(&json!({"pool_ids":[id],"expected_online_generation":before["reference"]["online_generation"]}))
        .send()
        .await
        .unwrap();
    assert_eq!(pending_new_pool.status(), 503);
    assert_eq!(
        pending_new_pool.json::<Value>().await.unwrap()["error"],
        "POOL_SCOPE_STREAM_RECOVERY_PENDING"
    );

    // The serving stream wins slot 102 while the wider candidate still lacks
    // its own proof. Keep the predecessor's full native input for archive replay.
    h.wire_versions.insert(old.clone(), 4);
    let mut predecessor = native_manifest(&h, &c, 102);
    predecessor.timestamp_ms = stale_proof.timestamp_ms;
    let extra = h.accounts.remove(&id).unwrap();
    h.wire_versions.insert(old.clone(), 5);
    h.save_manifest(&predecessor);
    h.send_block(&c, 102, true).await;
    wait(&parser, |s| {
        s.phase == "LIVE"
            && s.session_id == c.session
            && s.pending_scope_session.as_deref() == Some(candidate.session.as_str())
            && s.published_bank_slot == Some(102)
    })
    .await;
    let advanced: Value = read_baseline()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(advanced["pools"], before["pools"]);
    // A newly published Bank advances the generation even on the old session.
    // It must preserve that session's scope, writer authority and canonical epoch.
    for field in ["scope_hash", "writer_epoch", "canonical_epoch"] {
        assert_eq!(advanced["reference"][field], before["reference"][field]);
    }
    assert!(
        advanced["reference"]["online_generation"].as_u64().unwrap()
            > before["reference"]["online_generation"].as_u64().unwrap()
    );
    assert_eq!(
        advanced["reference"]["journal_seq"].as_u64().unwrap(),
        before["reference"]["journal_seq"].as_u64().unwrap() + 1
    );

    h.save_manifest(&stale_proof);
    let next = h.connection().await;
    assert_ne!(next.session, candidate.session);
    assert_ne!(next.session, c.session);
    assert_eq!(next.request.from_slot, Some(103));
    wait(&parser, |s| {
        s.phase == "LIVE"
            && s.session_id == c.session
            && s.pending_scope_session.as_deref() == Some(next.session.as_str())
            && s.published_bank_slot == Some(102)
    })
    .await;

    // Give the old source the same next Bank again. The clean-boundary retry
    // holds old frames for the bounded candidate turn while serving slot 102.
    let competing = native_manifest(&h, &c, 103);
    h.wire_versions.insert(old.clone(), 6);
    h.save_manifest(&competing);
    h.send_block(&c, 103, true).await;
    c.send.send(Ok(bytes(6, &[]))).await.unwrap();
    assert!(
        tokio::time::timeout(Duration::from_millis(100), c.client_requests.recv())
            .await
            .is_err(),
        "old source consumed frames during the bounded candidate turn"
    );
    let still_current: Value = read_baseline()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(still_current["reference"], advanced["reference"]);
    assert_eq!(still_current["pools"], advanced["pools"]);

    h.accounts.insert(id.clone(), extra);
    h.wire_versions.clear();
    let mut replayed = native_manifest(&h, &next, 103);
    replayed.timestamp_ms = competing.timestamp_ms;
    h.send_block(&next, 103, true).await;
    // A complete child block can arrive before the new session's first
    // manifest. The child must be persisted in order after promotion and
    // cannot make the smaller scope ready for the expanded request.
    h.send_block(&next, 104, false).await;
    h.save_manifest(&replayed);
    wait(&parser, |s| {
        s.session_id == next.session
            && s.phase == "LIVE"
            && s.pending_scope_session.is_none()
            && s.published_bank_slot == Some(103)
            && s.replay_sufficient
    })
    .await;
    let after: Value = read_baseline().await.unwrap().json().await.unwrap();
    let pool_ids = after["pools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pool| pool["pool_id"].as_str().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(pool_ids, BTreeSet::from([old.as_str(), id.as_str()]));
    let previous = &advanced["reference"];
    let current = &after["reference"];
    assert_eq!(current["block"]["number_or_slot"], 103);
    assert_eq!(current["block"]["parent_hash"], previous["block"]["hash"]);
    assert_eq!(current["canonical_epoch"], previous["canonical_epoch"]);
    assert_ne!(current["scope_hash"], previous["scope_hash"]);
    assert!(
        current["online_generation"].as_u64().unwrap()
            > previous["online_generation"].as_u64().unwrap()
    );
    assert_eq!(
        current["journal_seq"].as_u64().unwrap(),
        previous["journal_seq"].as_u64().unwrap() + 1,
        "scope promotion must not insert an intervening revocation"
    );
    assert_eq!(after["history_gaps"], before["history_gaps"]);
    let source: Value = serde_json::from_str(after["source"].as_str().unwrap()).unwrap();
    let transition = &source["scope_transition"];
    assert_eq!(&transition["previous"], previous);
    assert_eq!(transition["first_bank"]["slot"], 103);
    assert_eq!(transition["session_id"], next.session);
    assert_eq!(transition["previous_manifest_sha256"], xone_domain::hash(&predecessor).unwrap());

    let ordinary = native_manifest(&h, &next, 104);
    h.save_manifest(&ordinary);
    next.send.send(Ok(finalized_bank(104, 103, 204))).await.unwrap();
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(104)).await;
    let ordinary_snapshot: Value = read_baseline()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ordinary_snapshot["reference"]["block"]["number_or_slot"], 104);
    let ordinary_source: Value =
        serde_json::from_str(ordinary_snapshot["source"].as_str().unwrap()).unwrap();
    assert!(ordinary_source["scope_transition"].is_null());

    let before_seq = previous["journal_seq"].as_u64().unwrap();
    assert_eq!(
        client.get(handoff_url(before_seq)).send().await.unwrap().status(),
        401
    );
    let handoff_body = client
        .get(handoff_url(before_seq))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    let handoff: Value = serde_json::from_slice(&handoff_body).unwrap();
    let observations = handoff["observations"].as_array().unwrap();
    let records = handoff["journal"].as_array().unwrap();
    assert_eq!(observations.len(), 2);
    assert_eq!(records.len(), 2);
    let source_before: Value = serde_json::from_str(advanced["source"].as_str().unwrap()).unwrap();
    let witness_digest = hex::encode(Sha256::digest(witness_url.as_bytes()));
    for ((observation, record), (snapshot, expected_source)) in observations
        .iter()
        .zip(records)
        .zip([(&advanced, &source_before), (&after, &source)])
    {
        assert_eq!(observation["snapshot_ref"], snapshot["reference"]);
        assert_eq!(record["reference"], snapshot["reference"]);
        assert_eq!(record["kind"], "ONLINE_BASELINE_COMMIT");
        assert_eq!(record["pools"], snapshot["pools"]);
        assert_eq!(
            record["payload_hash"],
            xone_domain::hash(&record["pools"]).unwrap()
        );
        for field in [
            "source_id",
            "session_id",
            "bank_id",
            "wal_generation",
            "wal_cursor",
            "wal_record_sha256",
            "manifest_sha256",
            "catalog_identity",
            "finalized_witness",
        ]
        .into_iter()
        .chain(lineage_fields)
        {
            assert!(!expected_source[field].is_null(), "{field}");
            assert_eq!(
                observation["owner_source"][field], expected_source[field],
                "{field}"
            );
        }
        let witness = &observation["owner_source"]["finalized_witness"];
        assert_eq!(witness["source_sha256"], witness_digest);
        assert_eq!(witness["blockhash"], snapshot["reference"]["block"]["hash"]);
    }
    assert_eq!(observations[1]["owner_source"]["scope_transition"], *transition);
    let next_handoff: Value = client
        .get(handoff_url(current["journal_seq"].as_u64().unwrap()))
        .bearer_auth(token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(next_handoff.is_null());

    let terminal = native_manifest(&h, &next, 105);
    h.save_manifest(&terminal);
    h.send_block(&next, 105, true).await;
    let after_rotation = h.connection().await;
    let archives = h.directory.0.join("state/yellowstone/solana-localnet.archives");
    let segment = std::fs::read_dir(archives).unwrap().next().unwrap().unwrap().path();
    parser.close().await;
    http.close().await;
    witness_server.abort();
    drop(parser);
    drop(c);
    drop(candidate);
    drop(next);
    drop(after_rotation);

    let seal: Value = serde_json::from_slice(&std::fs::read(segment.join("OWNER_SEGMENT.json")).unwrap()).unwrap();
    let checksum = seal["checksum"].as_str().unwrap();
    let report = verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum).unwrap();
    assert_eq!(report["banks"][2]["session_id"], predecessor.session_id);
    assert!(report["banks"][2]["scope_transition"].is_null());
    assert_eq!(report["banks"][3]["scope_transition"], *transition);
    assert!(report["banks"][4]["scope_transition"].is_null());

    let pin = |index: usize| ArchivedBankPin {
        segment: &segment,
        checksum,
        slot: report["banks"][index]["bank"]["slot"].as_u64().unwrap(),
        blockhash: report["banks"][index]["blockhash"].as_str().unwrap(),
    };
    let pair = verify_archived_scope_handoff(&h.cfg, "solana:localnet", &[pin(2), pin(3)]).unwrap();
    let banks: Vec<Value> = serde_json::from_slice(&pair).unwrap();
    assert_eq!(banks[0]["bank_evidence"]["selected"]["scope_hash"], previous["scope_hash"]);
    assert_eq!(banks[1]["bank_evidence"]["selected"]["scope_hash"], current["scope_hash"]);
    assert_eq!(
        verify_archived_scope_handoff(&h.cfg, "solana:localnet", &[pin(1), pin(3)])
            .unwrap_err()
            .0,
        "WAL_ARCHIVED_SCOPE_HANDOFF_ORIGIN"
    );
    assert!(verify_archived_scope_handoff(&h.cfg, "solana:localnet", &[pin(2), pin(4)]).is_ok());

    let transition_directory = segment.join("SCOPE_TRANSITIONS");
    let old_digest = transition["previous_manifest_sha256"].as_str().unwrap();
    let old_raw = std::fs::read_dir(transition_directory).unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().unwrap().to_string_lossy().contains(old_digest))
        .unwrap();
    let mut altered = predecessor;
    altered.timestamp_ms += 1;
    write_json(&old_raw, &altered);
    assert!(verify_archived_segment(&h.cfg, "solana:localnet", &segment, checksum).is_err());
    assert!(verify_archived_scope_handoff(&h.cfg, "solana:localnet", &[pin(2), pin(3)]).is_err());
    if let Some(path) = std::env::var_os("XONE_SCOPE_HANDOFF_TEST_ARTIFACT") {
        use std::io::Write;

        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .unwrap()
            .write_all(&handoff_body)
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn zero_native_version_is_present_metadata_and_never_bypasses_stale_parent_fence() {
    let h = Harness::new().await;
    let (send, _) = tokio::sync::mpsc::channel(1);
    let (_, client_requests) = tokio::sync::mpsc::channel(1);
    let connection = Connection {
        session: "zero-native-version".into(),
        request: SubscribeRequest::default(),
        send,
        client_requests,
    };
    let mut manifest = h.manifest(&connection, 100);
    manifest.version = 2;
    manifest.native_writes = manifest
        .parent_accounts
        .iter()
        .map(|row| {
            let mut row = row.clone();
            row.write_slot = 100;
            row.write_bank_id = 200;
            row.write_version = 0;
            row
        })
        .collect();
    manifest.final_versions = manifest
        .native_writes
        .iter()
        .map(|row| FinalVersion {
            pubkey: row.pubkey.clone(),
            write_version: 0,
            account_sha256: account_fingerprint(&row.account().unwrap())
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect(),
        })
        .collect();
    h.save_manifest(&manifest);
    let path = h
        .directory
        .0
        .join("manifests/zero-native-version-100-200.json");
    let source = SourceSession {
        source_id: "public-geyser".into(),
        session_id: connection.session,
    };
    let bank = BankId {
        slot: 100,
        bank_id: 200,
    };
    let config = &h.cfg.config.yellowstone["solana:localnet"];
    let chain = &h.cfg.config.chains[0];
    let load = || BankManifest::load(&path, config, chain, &h.catalog, &source, &bank);
    let verified = load().expect("explicit observed version zero is not missing metadata");
    assert!(verified
        .native_writes
        .iter()
        .all(|account| account.write_version == 0));
    let mut assembler = StreamAssembler::new(StreamLimits {
        max_bytes: 8388608,
        max_slots: 16,
        max_updates: 1024,
    })
    .unwrap();
    assembler
        .anchor_versioned(verified.parent, verified.parent_proof, 1, verified.scope, 1)
        .unwrap();
    let error = assembler
        .seal_native_versions(&source, verified.native_writes)
        .unwrap_err();
    assert_eq!(error.0, "STREAM_STALE_ACCOUNT_VERSION");
    assert!(assembler.needs_reanchor());
    assert!(!assembler.ready());
    // Missing scalar identity and duplicate zero tuples remain invalid proofs.
    let mut missing = serde_json::to_value(&manifest).unwrap();
    missing["native_writes"][0]
        .as_object_mut()
        .unwrap()
        .remove("write_version");
    write_json(&path, &missing);
    assert!(load().is_err());
    manifest
        .native_writes
        .push(manifest.native_writes[0].clone());
    manifest.expected_account_updates += 1;
    write_json(&path, &manifest);
    assert!(load().is_err());
}
