//! Actual normal Parser, RocksDB and tonic gRPC, driven by an independent local
//! bank fixture. No supplier, token, live validator or mainnet access is required.
#[path = "support/owner_baseline.rs"]
mod owner_baseline;
use base64::{engine::general_purpose::STANDARD, Engine};
use owner_baseline::normal_bank;
use prost::Message;
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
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
struct Geyser(tokio::sync::mpsc::Sender<Connection>);
struct Subscribe(Geyser);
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
                .0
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
            if req.uri().path() != "/geyser.Geyser/Subscribe" {
                return Ok(tonic::Status::unimplemented("method").into_http());
            }
            Ok(tonic::server::Grpc::new(RawCodec)
                .streaming(Subscribe(s), req)
                .await)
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
    wire_versions: BTreeMap<String, u64>,
    wire_parent_hash: Option<String>,
    connections: tokio::sync::mpsc::Receiver<Connection>,
    server: tokio::task::JoinHandle<()>,
}
impl Harness {
    async fn new() -> Self {
        let directory = Temp::new();
        let (chain, accounts) = normal_bank::archive();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (send, connections) = tokio::sync::mpsc::channel(8);
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(Geyser(send))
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
            wire_versions: BTreeMap::new(),
            wire_parent_hash: None,
            connections,
            server,
        }
    }
    async fn connection(&mut self) -> Connection {
        tokio::time::timeout(Duration::from_secs(3), self.connections.recv())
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
                executable: false,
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
        let mut block = [
            scalar(1, slot),
            bytes(2, blockhash(slot).as_bytes()),
            scalar(7, slot - 1),
            bytes(
                8,
                self.wire_parent_hash
                    .clone()
                    .unwrap_or_else(|| blockhash(slot - 1))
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
                    scalar(4, 0),
                    scalar(5, 0),
                    bytes(6, &a.data),
                    scalar(7, self.wire_versions.get(id).copied().unwrap_or(slot - 98)),
                ]
                .concat(),
            ));
        }
        c.send.send(Ok(bytes(5, &block))).await.unwrap();
        if finalize {
            c.send.send(Ok(finalized(slot))).await.unwrap();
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
fn signed_history_v1() -> Value {
    use ring::signature::{Ed25519KeyPair, KeyPair};

    static BODY: std::sync::LazyLock<Value> = std::sync::LazyLock::new(|| {
        let payer = Ed25519KeyPair::from_seed_unchecked(&[9; 32]).unwrap();
        let mut message = vec![0x81, 1, 0, 0];
        message.extend_from_slice(&4u32.to_le_bytes()); // Compute-unit limit only.
        message.extend_from_slice(&[0; 32]); // Lifetime specifier.
        message.extend_from_slice(&[0, 1]); // Zero instructions, one static account.
        message.extend_from_slice(payer.public_key().as_ref());
        message.extend_from_slice(&300_000u32.to_le_bytes());
        json!({
            "signatures": [bs58::encode(payer.sign(&message)).into_string()],
            "message": {
                "accountKeys": [bs58::encode(payer.public_key().as_ref()).into_string()],
                "instructions": [], "recentBlockhash": blockhash(0),
                "header": {"numRequiredSignatures": 1, "numReadonlySignedAccounts": 0,
                           "numReadonlyUnsignedAccounts": 0},
                "transactionConfig": {"computeUnitLimit": 300000}
            }
        })
    });
    BODY.clone()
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
    bytes(
        3,
        &[
            scalar(1, slot),
            scalar(2, slot - 1),
            scalar(3, 2),
            scalar(5, slot + 100),
        ]
        .concat(),
    )
}
async fn wait(parser: &Parser, check: impl Fn(&xone_solana_ingest::service::StreamStatus) -> bool) {
    tokio::time::timeout(Duration::from_secs(4), async {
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
async fn api(parser: &Parser) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handler = parser.handler();
    (
        format!("http://{address}"),
        tokio::spawn(async move {
            axum::serve(listener, handler).await.unwrap();
        }),
    )
}
async fn baseline(url: &str) -> reqwest::Response {
    reqwest::Client::new()
        .get(format!("{url}/internal/chains/solana:localnet/baseline"))
        .send()
        .await
        .unwrap()
}

struct PublicHistoryRpc {
    genesis: String,
    label: &'static str,
    mode: std::sync::atomic::AtomicUsize,
    head: std::sync::atomic::AtomicU64,
    first_available_block: AtomicU64,
    large_archive_block: std::sync::atomic::AtomicBool,
    calls: std::sync::Mutex<Vec<Value>>,
    pending: tokio::sync::watch::Sender<bool>,
    block_wave: tokio::sync::Barrier,
    head_wave: tokio::sync::Barrier,
    boundary_wave: tokio::sync::Barrier,
    bound_head_reads: AtomicU64,
    retry_after_responses: AtomicU64,
    parallel_seed_failed: std::sync::atomic::AtomicBool,
    parallel_page_wave: tokio::sync::Barrier,
    release_first_page: tokio::sync::Semaphore,
    release_other_blocks: tokio::sync::Semaphore,
}
async fn public_history_rpc(
    axum::extract::State(s): axum::extract::State<std::sync::Arc<PublicHistoryRpc>>,
    axum::Json(body): axum::Json<Value>,
) -> (axum::http::StatusCode, axum::Json<Value>) {
    s.calls.lock().unwrap().push(body.clone());
    let mode = s.mode.load(Ordering::SeqCst);
    let method = body["method"].as_str().unwrap();
    let consecutive = matches!(mode, 45 | 46 | 48..=50 | 55 | 56 | 58 | 64..=67 | 72..=74);
    let last_parallel_slot = match mode {
        45 | 46 | 58 => 3,
        55 => 17,
        _ => 0,
    };
    let head = s.head.load(Ordering::SeqCst);
    let reads_bound_head = method == "getBlock"
        && body["params"][0] == head
        && body["params"][1]["transactionDetails"] == "none";
    if last_parallel_slot != 0
        && reads_bound_head
        && s.calls.lock().unwrap().iter().any(|r| {
            r["method"] == "getBlock"
                && r["params"][0] == last_parallel_slot
                && r["params"][1]["transactionDetails"] == "full"
        })
    {
        s.pending.send_replace(true);
    }
    if mode == 21 {
        if method == "getBlocks"
            || (reads_bound_head && s.bound_head_reads.fetch_add(1, Ordering::SeqCst) == 0)
        {
            s.parallel_page_wave.wait().await;
        }
        if reads_bound_head || matches!(method, "getGenesisHash" | "getSlot") {
            s.head_wave.wait().await;
        }
    }
    if mode == 30
        && ((method == "getBlocks" && body["params"][1] == 98)
            || (method == "getBlocksWithLimit" && body["params"][0] == 99)
            || (method == "getBlock"
                && body["params"][0] == 99
                && body["params"][1]["transactionDetails"] == "none"))
    {
        s.boundary_wave.wait().await;
    }
    if mode == 47 {
        if method == "getBlocks" {
            s.pending.send_replace(true);
            return (
                axum::http::StatusCode::SERVICE_UNAVAILABLE,
                axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":503}})),
            );
        }
        if method == "getGenesisHash" {
            s.pending
                .subscribe()
                .wait_for(|listed| *listed)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    let changed_closing_head = matches!(mode, 22 | 61 | 62 | 68..=70)
        && reads_bound_head
        && s.bound_head_reads.fetch_add(1, Ordering::SeqCst) > 0
        && matches!(mode, 22 | 62);
    if matches!(mode, 18 | 81) {
        let status = if mode == 18 {
            axum::http::StatusCode::TOO_MANY_REQUESTS
        } else {
            axum::http::StatusCode::SERVICE_UNAVAILABLE
        };
        return (
            status,
            axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":status.as_u16()}})),
        );
    }
    if method == "getBlocks" && mode == 4 {
        s.pending.send_replace(true);
        tokio::time::sleep(Duration::from_secs(10)).await;
    }
    if method == "getBlocks" && mode == 63 {
        s.pending.send_replace(true);
        s.release_first_page.acquire().await.unwrap().forget();
    }
    let result = match method {
        "getGenesisHash" => json!(if matches!(mode, 1 | 47) {
            blockhash(77)
        } else {
            s.genesis.clone()
        }),
        "getSlot" => json!(s.head.load(Ordering::SeqCst)),
        "getFirstAvailableBlock" => json!(s.first_available_block.load(Ordering::SeqCst)),
        "getBlocks" => {
            let from = body["params"][0].as_u64().unwrap();
            let to = body["params"][1].as_u64().unwrap();
            if matches!(mode, 73 | 74) && from == 129 {
                s.pending
                    .subscribe()
                    .wait_for(|started| *started)
                    .await
                    .unwrap();
            }
            if mode == 50 && from == 2 {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":503}})),
                );
            }
            if (2..=last_parallel_slot).contains(&from) {
                assert_eq!(from, to);
                s.parallel_page_wave.wait().await;
                if mode == 58 && from == 3 {
                    s.pending.send_replace(true);
                    s.release_first_page.acquire().await.unwrap().forget();
                } else if mode != 58 && from == 2 {
                    s.release_first_page.acquire().await.unwrap().forget();
                }
            }
            if mode == 56 && from == 2 {
                let attempts = s
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| call["method"] == "getBlocks" && call["params"][0] == 2)
                    .count();
                if attempts == 1 {
                    std::future::pending::<()>().await;
                } else if attempts == 2 {
                    s.pending.send_replace(true);
                    s.release_first_page.acquire().await.unwrap().forget();
                }
            }
            if mode == 67 && matches!(from, 2 | 3) {
                let first = s
                    .calls
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|call| call["method"] == "getBlocks" && call["params"][0] == from)
                    .count()
                    == 1;
                if first {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            if mode == 44
                || (matches!(mode, 42 | 53)
                    && s.retry_after_responses.fetch_add(1, Ordering::SeqCst) == 0)
            {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":429}})),
                );
            }
            if mode == 43 && from == 129 {
                tokio::time::sleep(Duration::from_millis(1100)).await;
            }
            if mode == 54 && from == 129 {
                tokio::time::sleep(Duration::from_millis(2100)).await;
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":503}})),
                );
            }
            if mode == 23 && from == 129 {
                s.pending
                    .subscribe()
                    .wait_for(|started| *started)
                    .await
                    .unwrap();
            }
            let floor = s.first_available_block.load(Ordering::SeqCst);
            if mode == 19 && from < floor {
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(
                        json!({"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"Block cleaned up"}}),
                    ),
                );
            }
            if mode == 10 && to - from >= 50 {
                return (
                    axum::http::StatusCode::TOO_MANY_REQUESTS,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":429}})),
                );
            }
            if matches!(mode, 61 | 62 | 68) && from == 1 && to == 128 {
                json!([128])
            } else if matches!(mode, 69 | 70) && from == 1 && (127..=128).contains(&to) {
                json!((127..=to).collect::<Vec<_>>())
            } else if consecutive {
                json!((from..=to).collect::<Vec<_>>())
            } else if mode == 2 {
                json!([to + 1])
            } else if mode == 7 || (mode == 20 && from < floor) {
                json!([])
            } else if mode == 26 && to == 99 {
                json!([99])
            } else if matches!(mode, 8 | 21) || (matches!(mode, 23 | 43 | 53 | 54) && from < 98) {
                json!([98, 99, 100])
            } else {
                json!((from.max(98)..=to).collect::<Vec<_>>())
            }
        }
        "getBlocksWithLimit" => {
            if matches!(mode, 69 | 70) && body["params"][0] == 129 {
                s.pending.send_replace(true);
                if mode == 70 {
                    return (
                        axum::http::StatusCode::SERVICE_UNAVAILABLE,
                        axum::Json(json!({})),
                    );
                }
            }
            if matches!(mode, 8 | 68) && body["params"][0] == 129 {
                s.pending
                    .subscribe()
                    .wait_for(|header_requested| *header_requested)
                    .await
                    .unwrap();
            }
            if mode == 57 && body["params"][0] == 129 {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({})),
                );
            }
            let slot = if consecutive {
                body["params"][0].as_u64().unwrap()
            } else if mode == 8 {
                150
            } else if matches!(mode, 21 | 43 | 53 | 54) {
                129
            } else if mode == 31 && body["params"][0] == 99 {
                100
            } else {
                body["params"][0]
                    .as_u64()
                    .unwrap()
                    .max(98)
                    .max(if mode == 20 {
                        s.first_available_block.load(Ordering::SeqCst)
                    } else {
                        0
                    })
            };
            if slot <= s.head.load(Ordering::SeqCst) {
                json!([slot])
            } else {
                json!([])
            }
        }
        "getBlock" => {
            let slot = body["params"][0].as_u64().unwrap();
            let details = body["params"][1]["transactionDetails"].as_str().unwrap();
            if mode == 8 && slot == 129 && details == "none" {
                s.pending.send_replace(true);
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({})),
                );
            }
            if matches!(mode, 61 | 62 | 68) {
                if slot == 128 && details == "full" {
                    s.release_first_page.acquire().await.unwrap().forget();
                }
                if slot == 129 && details == "none" {
                    s.pending.send_replace(true);
                }
            }
            if matches!(mode, 69 | 70)
                && (127..=128).contains(&slot)
                && matches!(details, "full" | "signatures")
            {
                s.block_wave.wait().await;
                if slot == 128 && details == "full" {
                    s.release_first_page.acquire().await.unwrap().forget();
                    if mode == 70 {
                        return (
                            axum::http::StatusCode::SERVICE_UNAVAILABLE,
                            axum::Json(json!({})),
                        );
                    }
                } else {
                    s.release_other_blocks.acquire().await.unwrap().forget();
                }
            }
            if mode == 59 && matches!((slot, details), (100, "full") | (101, "none")) {
                s.boundary_wave.wait().await;
            }
            if matches!((mode, slot, details), (76, 100, "full") | (77, 101, "none")) {
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"error":{"code":-32001}})),
                );
            }
            if mode == 80 && slot == 101 && details == "none" {
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(json!({"jsonrpc":"2.0","id":1,"result":{"padding":"x".repeat(4 << 20)}})),
                );
            }
            if mode == 60 && slot == 101 && details == "none" {
                s.pending.send_replace(true);
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({})),
                );
            }
            if mode == 60 && slot == 100 && details == "full" {
                s.pending
                    .subscribe()
                    .wait_for(|unavailable| *unavailable)
                    .await
                    .unwrap();
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
            if matches!(mode, 45 | 46 | 48 | 55 | 56 | 58 | 64 | 65 | 67)
                && slot == 2
                && details == "full"
                && !s.parallel_seed_failed.swap(true, Ordering::SeqCst)
            {
                return (
                    axum::http::StatusCode::SERVICE_UNAVAILABLE,
                    axum::Json(json!({})),
                );
            }
            if mode == 27 && details == "full" {
                tokio::time::sleep(Duration::from_millis(550)).await;
            }
            if mode == 71 && slot == 99 && details == "full" {
                s.pending.send_replace(true);
                std::future::pending::<()>().await;
            }
            if mode == 72 && slot == 3 && details == "full" {
                s.release_first_page.acquire().await.unwrap().forget();
            }
            if details == "full"
                && ((mode == 72 && slot == 5) || (matches!(mode, 73 | 74) && slot == 129))
            {
                s.pending.send_replace(true);
            }
            if details == "full"
                && ((matches!(mode, 28 | 30 | 31) && slot == 99)
                    || (matches!(mode, 29 | 40) && slot == 98))
            {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            if matches!(mode, 32 | 34 | 36..=39) && slot == 98 && details == "full" {
                s.pending
                    .subscribe()
                    .wait_for(|failed| *failed)
                    .await
                    .unwrap();
            }
            if details == "full"
                && ((matches!(mode, 32 | 34) && slot == 99)
                    || (mode == 33 && slot == 98)
                    || (mode == 35 && slot == 100))
            {
                s.pending.send_replace(true);
                let status = if mode == 32 {
                    axum::http::StatusCode::TOO_MANY_REQUESTS
                } else {
                    axum::http::StatusCode::SERVICE_UNAVAILABLE
                };
                return (status, axum::Json(json!({})));
            }
            if (slot == 99
                && ((matches!(mode, 36 | 38) && details == "full")
                    || (matches!(mode, 37 | 39) && details == "signatures")))
                || (mode == 41 && slot == 98 && details == "signatures")
            {
                s.pending.send_replace(true);
                let reply = match mode {
                    38 => json!({"jsonrpc":"2.0","id":1,"result":null}),
                    39 => json!({"jsonrpc":"2.0","id":2,"error":{"code":-32004}}),
                    _ => json!({"jsonrpc":"2.0","id":1,"error":{"code":-32004}}),
                };
                return (axum::http::StatusCode::OK, axum::Json(reply));
            }
            if mode == 17 && slot == 98 && details == "full" {
                return (
                    axum::http::StatusCode::OK,
                    axum::Json(
                        json!({"jsonrpc":"2.0","id":1,"error":{"code":-32001,"message":"Block cleaned up"}}),
                    ),
                );
            }
            if mode == 15 && (98..=99).contains(&slot) && matches!(details, "full" | "signatures") {
                s.block_wave.wait().await;
                if slot == 98 && details == "full" {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
            if mode == 3 && slot == 98 {
                Value::Null
            } else {
                let parent = if matches!(mode, 45 | 46 | 72..=74) {
                    slot - 1
                } else if slot == 98
                    || (matches!(mode, 61 | 62 | 68) && slot == 128)
                    || (matches!(mode, 69 | 70) && slot == 127)
                {
                    0
                } else if mode == 31 && slot == 100 {
                    98
                } else if (mode == 8 && slot == 150)
                    || (matches!(mode, 21 | 23 | 43 | 53 | 54) && slot == 129)
                {
                    100
                } else {
                    slot - 1
                };
                let mut transactions = if slot == 98
                    || (matches!(mode, 25 | 26 | 57) && slot >= 98)
                    || (matches!(mode, 51 | 52 | 75) && slot == 99)
                    || (matches!(mode, 64 | 65) && (2..=4).contains(&slot))
                    || (mode == 66 && (1..=4).contains(&slot))
                {
                    json!([{
                        "version": if mode == 9 { 2 } else { 1 },
                        "transaction": signed_history_v1(),
                        "meta": {"fee":5000,"err":null,"preBalances":[6000],"postBalances":[1000]}
                    }])
                } else {
                    json!([])
                };
                if s.large_archive_block.load(Ordering::SeqCst) && slot == 98 && details == "full" {
                    transactions[0]["meta"]["logMessages"] = json!(["x".repeat((4 << 20) + 1024)]);
                }
                if mode == 75 && slot == 99 && details == "full" {
                    transactions[0]["meta"]["logMessages"] = json!(["x".repeat((4 << 20) + 1024)]);
                }
                if slot == 98 && details == "full" {
                    if mode == 78 {
                        transactions[0]["transaction"]["signatures"][0] =
                            json!(bs58::encode([77u8; 64]).into_string());
                    }
                    if mode == 79 {
                        transactions[0]["meta"]["fee"] = json!(5001);
                    }
                }
                if matches!(mode, 25 | 26 | 57) && slot >= 98 && details == "full" {
                    transactions[0]["meta"]["logMessages"] = json!(["x".repeat(4 << 20)]);
                }
                if matches!(mode, 51 | 52) && matches!(slot, 98 | 99) && details == "full" {
                    transactions[0]["meta"]["logMessages"] = json!([""]);
                }
                if matches!(mode, 64 | 65) && (2..=4).contains(&slot) && details == "full" {
                    let length = if mode == 64 { 9 << 19 } else { 7 << 20 };
                    transactions[0]["meta"]["logMessages"] = json!(["x".repeat(length)]);
                }
                if mode == 66 && (1..=4).contains(&slot) && details == "full" {
                    transactions[0]["meta"]["logMessages"] = json!(["x".repeat(7 << 19)]);
                }
                let previous = if (mode == 11 && slot == 129)
                    || (mode == 13 && slot == 98 && details == "signatures")
                    || (matches!(mode, 16 | 60) && slot == 100)
                    || changed_closing_head
                    || (mode == 46 && slot == 3 && matches!(details, "full" | "signatures"))
                {
                    blockhash(77)
                } else {
                    blockhash(parent)
                };
                let hash = if mode == 74 && slot == 129 && matches!(details, "full" | "signatures")
                {
                    blockhash(77)
                } else {
                    blockhash(slot)
                };
                // Opening, body and closing reads describe the same fixed Bank.
                let block_time = if mode == 6 {
                    xone_observability::now_ms() / 1000 + 60
                } else {
                    1_700_000_000
                };
                let mut block = json!({"blockhash":hash, "previousBlockhash":previous,
                       "parentSlot":parent, "blockTime":block_time});
                match details {
                    "full" => {
                        block["transactions"] = if mode == 12 { json!([]) } else { transactions }
                    }
                    "signatures" if mode != 14 => {
                        block["signatures"] = json!(transactions
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|tx| &tx["transaction"]["signatures"][0])
                            .collect::<Vec<_>>());
                    }
                    _ => {}
                }
                block
            }
        }
        _ => panic!("history requested an account-state method: {method}"),
    };
    let mut reply = json!({"jsonrpc":"2.0","id":1,"result":result,"test_source":s.label});
    if matches!(mode, 51 | 52)
        && method == "getBlock"
        && matches!(body["params"][0].as_u64(), Some(98 | 99))
        && body["params"][1]["transactionDetails"] == "full"
    {
        let target = if mode == 51 { 7 << 20 } else { (6 << 20) - (4 << 10) };
        let overhead = serde_json::to_vec(&reply).unwrap().len();
        reply["result"]["transactions"][0]["meta"]["logMessages"][0] =
            json!("x".repeat(target - overhead));
    }
    if mode == 52 && method == "getBlocks" {
        // The bodies fit the early Base64 estimate. The raw enumeration
        // receipt makes the closed page exceed its serialization budget.
        reply["test_padding"] = json!("x".repeat(16 << 10));
    }
    (axum::http::StatusCode::OK, axum::Json(reply))
}
async fn history_rpc(
    genesis: &str,
    label: &'static str,
    mode: usize,
) -> (
    String,
    std::sync::Arc<PublicHistoryRpc>,
    tokio::task::JoinHandle<()>,
) {
    let (pending, _) = tokio::sync::watch::channel(false);
    let state = std::sync::Arc::new(PublicHistoryRpc {
        genesis: genesis.into(),
        label,
        mode: std::sync::atomic::AtomicUsize::new(mode),
        head: std::sync::atomic::AtomicU64::new(100),
        first_available_block: AtomicU64::new(0),
        large_archive_block: std::sync::atomic::AtomicBool::new(mode == 24),
        calls: std::sync::Mutex::new(Vec::new()),
        pending,
        block_wave: tokio::sync::Barrier::new(if matches!(mode, 69 | 70) { 5 } else { 4 }),
        head_wave: tokio::sync::Barrier::new(3),
        boundary_wave: tokio::sync::Barrier::new(if mode == 30 { 3 } else { 2 }),
        bound_head_reads: AtomicU64::new(0),
        retry_after_responses: AtomicU64::new(0),
        parallel_seed_failed: std::sync::atomic::AtomicBool::new(false),
        parallel_page_wave: tokio::sync::Barrier::new(if mode == 55 { 16 } else { 2 }),
        release_first_page: tokio::sync::Semaphore::new(0),
        release_other_blocks: tokio::sync::Semaphore::new(0),
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route("/", axum::routing::post(public_history_rpc))
        .layer(axum::middleware::map_response(
            move |mut response: axum::response::Response| async move {
                if response.status() == axum::http::StatusCode::TOO_MANY_REQUESTS
                    && matches!(mode, 42 | 44 | 53)
                {
                    let seconds = if mode == 44 { "30" } else { "2" };
                    response
                        .headers_mut()
                        .insert(axum::http::header::RETRY_AFTER, seconds.parse().unwrap());
                }
                response
            },
        ))
        .with_state(state.clone());
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, state, server)
}

async fn setup(
    mode: usize,
) -> (
    Harness,
    std::sync::Arc<PublicHistoryRpc>,
    tokio::task::JoinHandle<()>,
) {
    let mut h = Harness::new().await;
    let chain = &mut h.cfg.config.chains[0];
    let (url, state, server) = history_rpc(&chain.genesis_hash, "primary", mode).await;
    chain.rpc_urls = vec![url];
    h.cfg.config.history.enabled = true;
    h.cfg.config.history.max_worker_share = 0.15;
    (h, state, server)
}
async fn history_status(url: &str) -> Value {
    reqwest::Client::new()
        .get(format!(
            "{url}/internal/chains/solana:localnet/history-status"
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}
async fn wait_history(url: &str, predicate: impl Fn(&Value) -> bool) -> Value {
    wait_history_within(url, Duration::from_secs(5), predicate).await
}
async fn wait_history_within(
    url: &str,
    timeout: Duration,
    predicate: impl Fn(&Value) -> bool,
) -> Value {
    let result = tokio::time::timeout(timeout, async {
        loop {
            let status = history_status(url).await;
            if predicate(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    match result {
        Ok(status) => status,
        Err(_) => panic!("last history status: {}", history_status(url).await),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn normal_tonic_history_http_commits_facts_without_changing_online_reference() {
    let (mut h, source, server) = setup(15).await;
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    assert_eq!(
        c.request.from_slot, None,
        "history must not turn the live subscription into old-slot replay"
    );
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let before: Value = baseline(&url).await.json().await.unwrap();
    let state = wait_history(&url, |s| {
        s["queue"]["records"] == 1 && s["queue"]["source_status"] == "QUOTA_PAUSED"
    })
    .await;
    assert_eq!(state["queue"]["limits"]["max_records"], 1);
    assert_eq!(state["queue"]["historical_accounts_complete"], false);
    assert_eq!(state["queue"]["jobs"][0]["phase"], "Complete");
    assert!(
        c.client_requests.is_empty(),
        "history must not modify the Yellowstone subscription"
    );
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(before["reference"], after["reference"]);
    {
        let calls = source.calls.lock().unwrap();
        assert!(calls.iter().any(|r| r["method"] == "getBlocks"));
        assert!(calls.iter().any(|r| r["method"] == "getBlock"
            && r["params"][1]["transactionDetails"] == "full"
            && r["params"][1]["maxSupportedTransactionVersion"] == 1));
        assert!(calls.iter().all(|r| [
            "getGenesisHash",
            "getSlot",
            "getBlocks",
            "getBlocksWithLimit",
            "getBlock"
        ]
        .contains(&r["method"].as_str().unwrap())));
    }
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);
    drop(c);
    {
        use xone_solana_ingest::{history_queue::*, store::Store};
        let chain = &h.cfg.config.chains[0];
        let db = std::sync::Arc::new(std::sync::Mutex::new(
            Store::open(
                &h.directory.0.join("state/solana-localnet"),
                &chain.owner_service,
                chain.assignment_version,
            )
            .unwrap(),
        ));
        let q = HistoryQueue::open(
            db.clone(),
            HistoryRegistration::new(
                &chain.key,
                &chain.genesis_hash,
                &chain.rpc_urls[0],
                true,
                HistoryLimits::default(),
            )
            .unwrap(),
        )
        .unwrap();
        let pages = q.pages(1).unwrap();
        assert_eq!(pages.len(), 1);
        assert_eq!(
            pages[0].verification,
            "PUBLIC_RPC_FINALIZED_TRANSACTIONS_META_SIGNATURES_RAW_V2"
        );
        assert!(!pages[0].historical_accounts_complete);
        assert_eq!(pages[0].skipped[0].from, 1);
        assert_eq!(pages[0].skipped[0].to, 97);
        assert_eq!(pages[0].produced[0].transactions[0]["meta"]["fee"], 5000);
        assert_eq!(pages[0].produced[0].transactions[0]["version"], 1);
        let block_reads = pages[0]
            .raw
            .iter()
            .filter_map(|receipt| {
                let details = receipt.params[1]["transactionDetails"].as_str()?;
                (receipt.method == "getBlock" && matches!(details, "full" | "signatures"))
                    .then(|| (receipt.params[0].as_u64().unwrap(), details))
            })
            .collect::<Vec<_>>();
        assert_eq!(
            block_reads,
            [
                (98, "full"),
                (98, "signatures"),
                (99, "full"),
                (99, "signatures")
            ]
        );
        assert_eq!(
            pages[0].produced[0].transactions[0]["transaction"]["message"]["transactionConfig"]
                ["computeUnitLimit"],
            300000
        );
        assert_eq!(
            pages[0]
                .raw
                .iter()
                .filter(|r| r.method == "getBlocks")
                .count(),
            1
        );
    }
    let prior_range_requests = || {
        source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "getBlocks" && r["params"][0] == 1)
            .count()
    };
    let committed_range_requests = prior_range_requests();
    assert!(committed_range_requests > 0);
    source.head.store(101, Ordering::SeqCst);
    h.cfg.config.history.solana_archive_max_pages = Some(2);
    let second = Parser::new(h.cfg.clone()).unwrap();
    second.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 101));
    h.send_block(&c, 101, true).await;
    wait(&second, |s| s.phase == "LIVE").await;
    let (url, http) = api(&second).await;
    let status = wait_history(&url, |s| s["queue"]["records"] == 2).await;
    assert_eq!(status["queue"]["limits"]["max_records"], 2);
    assert_eq!(status["queue"]["covered_ranges"][0]["from"], 1);
    assert_eq!(status["queue"]["covered_ranges"][0]["to"], 100);
    assert_eq!(
        prior_range_requests(),
        committed_range_requests,
        "restart must not replay already committed history"
    );
    second.close().await;
    http.abort();
    server.abort();
}

#[derive(Default)]
struct ArchiveStore {
    manifest_writable: std::sync::atomic::AtomicBool,
    unavailable_manifest_from: AtomicU64,
    manifest_gate: std::sync::Mutex<Option<ManifestGate>>,
    payload_puts: AtomicU64,
    payload_gets: AtomicU64,
    manifest_readbacks: AtomicU64,
    restore_wave: std::sync::Mutex<Option<std::sync::Arc<tokio::sync::Barrier>>>,
    objects: std::sync::Mutex<BTreeMap<String, Vec<u8>>>,
}

struct ManifestGate {
    from: u64,
    release: std::sync::Arc<tokio::sync::Semaphore>,
    started: tokio::sync::watch::Sender<bool>,
}

async fn archive_object(
    axum::extract::State(store): axum::extract::State<std::sync::Arc<ArchiveStore>>,
    axum::extract::Path((digest, file)): axum::extract::Path<(String, String)>,
    method: axum::http::Method,
    headers: axum::http::HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    use axum::{http::StatusCode, response::IntoResponse};

    if headers.get("authorization").and_then(|v| v.to_str().ok())
        != Some("Bearer local-history-object-test-token")
    {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    assert!(matches!(file.as_str(), "page.json" | "manifest.json"));
    let key = format!("{digest}/{file}");
    if method == axum::http::Method::GET {
        if file == "page.json" {
            store.payload_gets.fetch_add(1, Ordering::SeqCst);
            let wave = store.restore_wave.lock().unwrap().clone();
            if let Some(wave) = wave {
                wave.wait().await;
            }
        }
        return match store.objects.lock().unwrap().get(&key) {
            Some(value) => {
                if file == "manifest.json" {
                    store.manifest_readbacks.fetch_add(1, Ordering::SeqCst);
                }
                (StatusCode::OK, value.clone()).into_response()
            }
            None => StatusCode::NOT_FOUND.into_response(),
        };
    }
    assert_eq!(headers["if-none-match"], "*");
    if file == "manifest.json" {
        if !store.manifest_writable.load(Ordering::SeqCst) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let from = serde_json::from_slice::<Value>(&body).unwrap()["from"]
            .as_u64()
            .unwrap();
        let unavailable_from = store.unavailable_manifest_from.load(Ordering::SeqCst);
        if unavailable_from != 0 && from == unavailable_from {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let gate = {
            let mut gate = store.manifest_gate.lock().unwrap();
            if gate
                .as_ref()
                .is_some_and(|gate| from == gate.from)
            {
                gate.take()
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.started.send_replace(true);
            gate.release.acquire().await.unwrap().forget();
        }
    }
    let mut objects = store.objects.lock().unwrap();
    if objects.contains_key(&key) {
        return StatusCode::PRECONDITION_FAILED.into_response();
    }
    if file == "page.json" {
        store.payload_puts.fetch_add(1, Ordering::SeqCst);
    }
    objects.insert(key, body.to_vec());
    StatusCode::CREATED.into_response()
}

async fn serve_history_archive(
    cfg: &mut ConfigSnapshot,
    store: std::sync::Arc<ArchiveStore>,
    max_pages: u64,
) -> tokio::task::JoinHandle<()> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new()
        .route(
            "/solana-history/v1/{digest}/{file}",
            axum::routing::get(archive_object).put(archive_object),
        )
        .layer(axum::extract::DefaultBodyLimit::max(16 << 20))
        .with_state(store);
    cfg.config.history.solana_archive_offload = true;
    cfg.config.history.solana_archive_max_pages = Some(max_pages);
    cfg.config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 5000;
    cfg.config.journal.checkpoint_store = Some(
        serde_json::from_value(json!({"base_url":address,"allow_plaintext_development":true}))
            .unwrap(),
    );
    cfg.config
        .journal
        .source_auth_tokens
        .insert(address, "local-history-object-test-token".into());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_commits_while_a_previous_page_waits_for_its_archive_manifest() {
    use std::sync::Arc;

    let (mut h, source, server) = setup(23).await;
    source.head.store(130, Ordering::SeqCst);
    h.cfg.config.journal.request_timeout_ms = 5_000;
    let store = Arc::new(ArchiveStore::default());
    store.manifest_writable.store(true, Ordering::SeqCst);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *store.manifest_gate.lock().unwrap() = Some(ManifestGate {
        from: 1,
        release: gate.clone(),
        started: source.pending.clone(),
    });
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 2).await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 130));
    h.send_block(&c, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let mut manifest_started = source.pending.subscribe();
    let reached_manifest = tokio::time::timeout(
        Duration::from_secs(3),
        manifest_started.wait_for(|started| *started),
    )
    .await
    .is_ok_and(|result| result.is_ok());
    if !reached_manifest {
        panic!(
            "manifest did not reach the hold point: {}",
            history_status(&url).await
        );
    }
    let current: Value = baseline(&url).await.json().await.unwrap();
    let state = tokio::time::timeout(
        Duration::from_secs(2),
        wait_history(&url, |s| s["queue"]["records"] == 2),
    )
    .await
    .expect("the second page must commit before the held manifest is released");
    assert_eq!(state["queue"]["archived_records"], 0);
    assert_eq!(state["queue"]["local_records"], 2);
    assert_eq!(state["queue"]["covered_ranges"][0]["to"], 129);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 1);
    assert_eq!(store.objects.lock().unwrap().len(), 1);
    gate.add_permits(1);
    let archived = wait_history(&url, |s| s["queue"]["archived_records"] == 2).await;
    assert_eq!(archived["queue"]["local_records"], 0);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["reference"], current["reference"]);
    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_reclaims_a_new_page_while_a_following_history_read_is_held() {
    use std::sync::Arc;

    let (mut h, source, server) = setup(58).await;
    h.cfg.config.history.solana_parallel_pages = Some(2);
    h.cfg.config.journal.request_timeout_ms = 5000;
    let store = Arc::new(ArchiveStore::default());
    store.manifest_writable.store(true, Ordering::SeqCst);
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 4).await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 8000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    tokio::time::timeout(
        Duration::from_secs(4),
        source.pending.subscribe().wait_for(|held| *held),
    )
    .await
    .expect("the second page in the batch must reach its hold point")
    .unwrap();
    let state = wait_history_within(&url, Duration::from_secs(2), |s| {
        s["queue"]["archived_records"] == 2
    })
    .await;
    assert_eq!(state["queue"]["records"], 2);
    assert_eq!(state["queue"]["covered_ranges"][0]["to"], 2);
    assert_eq!(state["queue"]["local_records"], 0);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    assert!(state["queue"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .any(|job| { job["phase"] == "Running" && job["next"] == 3 }));
    assert!(baseline(&url).await.status().is_success());

    source.release_first_page.add_permits(1);
    let state = wait_history(&url, |s| {
        s["queue"]["covered_ranges"][0]["to"]
            .as_u64()
            .is_some_and(|end| end >= 3)
    })
    .await;
    assert!(state["queue"]["records"].as_u64().unwrap() >= 3);
    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fresh_history_archives_reclaim_later_pages_while_an_earlier_manifest_waits() {
    use std::sync::Arc;

    let (mut h, source, server) = setup(58).await;
    h.cfg.config.history.solana_parallel_pages = Some(3);
    h.cfg.config.journal.request_timeout_ms = 5000;
    let store = Arc::new(ArchiveStore::default());
    store.manifest_writable.store(true, Ordering::SeqCst);
    let (started, mut earlier_manifest) = tokio::sync::watch::channel(false);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    *store.manifest_gate.lock().unwrap() = Some(ManifestGate {
        from: 2,
        release: release.clone(),
        started,
    });
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 4).await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 10000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;

    tokio::time::timeout(
        Duration::from_secs(4),
        earlier_manifest.wait_for(|seen| *seen),
    )
    .await
    .expect("the first newly committed manifest reaches the upload hold")
    .unwrap();
    let online: Value = baseline(&url).await.json().await.unwrap();
    source.release_first_page.add_permits(1);
    let published = |from: u64| {
        store.objects.lock().unwrap().iter().any(|(key, raw)| {
            key.ends_with("/manifest.json")
                && serde_json::from_slice::<Value>(raw).unwrap()["from"] == from
        })
    };
    // The read wave can commit more pages after slot 3. Only the page whose
    // manifest is still held must occupy local quota once the others settle.
    let held = wait_history_within(&url, Duration::from_secs(2), |status| {
        let queue = &status["queue"];
        queue["local_records"] == 1
            && queue["covered_ranges"][0]["to"]
                .as_u64()
                .is_some_and(|end| end >= 3)
            && published(3)
    })
    .await;
    let committed = held["queue"]["records"].as_u64().unwrap();
    assert!(committed >= 3);
    assert_eq!(held["queue"]["archived_records"], committed - 1);
    assert!(published(1));
    assert!(!published(2));
    assert!(baseline(&url).await.status().is_success());
    release.add_permits(1);
    let archived = wait_history(&url, |status| {
        status["queue"]["local_records"] == 0 && published(2)
    })
    .await;
    let total = archived["queue"]["records"].as_u64().unwrap();
    assert!(total >= committed);
    assert_eq!(archived["queue"]["archived_records"], total);
    assert!(store.payload_puts.load(Ordering::SeqCst) >= total);
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["reference"], online["reference"]);

    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn later_history_archive_reclaims_quota_while_earlier_upload_waits() {
    use std::sync::Arc;

    let (mut h, source, server) = setup(23).await;
    source.head.store(130, Ordering::SeqCst);
    source.pending.send_replace(true);
    h.cfg.config.history.solana_parallel_pages = Some(2);
    h.cfg.config.journal.request_timeout_ms = 5_000;
    let window = Duration::from_secs(10);
    let store = Arc::new(ArchiveStore::default());
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 2).await;
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 130));
    h.send_block(&c, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let retained = wait_history_within(&url, window, |s| {
        s["queue"]["records"] == 2 && s["archive_error"] == "CHECKPOINT_REMOTE_PUT_STATUS"
    })
    .await;
    assert_eq!(retained["queue"]["local_records"], 2);
    assert_eq!(retained["queue"]["archived_records"], 0);
    let online: Value = baseline(&url).await.json().await.unwrap();

    let (started, mut earlier_manifest) = tokio::sync::watch::channel(false);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    *store.manifest_gate.lock().unwrap() = Some(ManifestGate {
        from: 1,
        release: release.clone(),
        started,
    });
    store.manifest_writable.store(true, Ordering::SeqCst);
    tokio::time::timeout(window, earlier_manifest.wait_for(|started| *started))
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let has_later_manifest = store.objects.lock().unwrap().iter().any(|(key, raw)| {
                key.ends_with("/manifest.json")
                    && serde_json::from_slice::<Value>(raw).unwrap()["from"] == 129
            });
            if has_later_manifest {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the later manifest must upload while the earlier manifest is held");
    let held = wait_history_within(&url, window, |s| s["queue"]["archived_records"] == 1).await;
    assert_eq!(held["queue"]["local_records"], 1);
    release.add_permits(1);

    let archived = wait_history_within(&url, window, |s| s["queue"]["archived_records"] == 2).await;
    assert_eq!(archived["queue"]["local_records"], 0);
    assert_eq!(archived["queue"]["covered_ranges"][0]["to"], 129);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    assert_eq!(store.objects.lock().unwrap().len(), 4);
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(after["reference"], online["reference"]);
    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_rotates_past_a_failing_manifest_with_a_single_page_window() {
    use std::sync::Arc;

    let (mut h, source, server) = setup(23).await;
    source.head.store(130, Ordering::SeqCst);
    source.pending.send_replace(true);
    h.cfg.config.history.solana_parallel_pages = Some(1);
    h.cfg.config.journal.request_timeout_ms = 5_000;
    let store = Arc::new(ArchiveStore::default());
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 2).await;
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let connection = h.connection().await;
    h.save_manifest(&h.manifest(&connection, 130));
    h.send_block(&connection, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let window = Duration::from_secs(10);
    wait_history_within(&url, window, |s| s["queue"]["local_records"] == 2).await;

    store.unavailable_manifest_from.store(1, Ordering::SeqCst);
    store.manifest_writable.store(true, Ordering::SeqCst);
    let partial = wait_history_within(&url, window, |s| s["queue"]["archived_records"] == 1)
        .await;
    assert_eq!(partial["queue"]["local_records"], 1);
    assert!(store.objects.lock().unwrap().iter().any(|(key, bytes)| {
        key.ends_with("/manifest.json")
            && serde_json::from_slice::<Value>(bytes).unwrap()["from"] == 129
    }));
    assert!(baseline(&url).await.status().is_success());

    store.unavailable_manifest_from.store(0, Ordering::SeqCst);
    let complete = wait_history_within(&url, window, |s| s["queue"]["archived_records"] == 2)
        .await;
    assert_eq!(complete["queue"]["local_records"], 0);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archive_retains_the_verified_receipt_through_a_busy_owner() {
    use std::sync::{Arc, Mutex};
    use xone_solana_ingest::{history_runtime::HistoryRuntime, store::Store};

    let (mut h, _, source) = setup(0).await;
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    h.cfg.config.journal.request_timeout_ms = 3000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    wait_history(&url, |s| s["queue"]["local_records"] == 1).await;
    parser.close().await;
    http.abort();
    let _ = http.await;
    drop(parser);
    drop(c);

    let store = Arc::new(ArchiveStore::default());
    store.manifest_writable.store(true, Ordering::SeqCst);
    let (started, mut manifest) = tokio::sync::watch::channel(false);
    let release_manifest = Arc::new(tokio::sync::Semaphore::new(0));
    *store.manifest_gate.lock().unwrap() = Some(ManifestGate {
        from: 1,
        release: release_manifest.clone(),
        started,
    });
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 1).await;
    let chain = &h.cfg.config.chains[0];
    let owner = Arc::new(Mutex::new(
        Store::open(
            &h.directory.0.join("state/solana-localnet"),
            &chain.owner_service,
            chain.assignment_version,
        )
        .unwrap(),
    ));
    let runtime = HistoryRuntime::new(
        &h.cfg,
        &BTreeMap::from([(chain.key.clone(), owner.clone())]),
    )
    .unwrap();
    let hold_owner = |owner: Arc<Mutex<Store>>| async move {
        let (locked, held) = tokio::sync::oneshot::channel();
        let (unlock, release) = std::sync::mpsc::channel();
        let holder = tokio::task::spawn_blocking(move || {
            let _guard = owner.lock().unwrap();
            locked.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(4)).unwrap();
        });
        held.await.unwrap();
        (unlock, holder)
    };
    let (_stop, receiver) = tokio::sync::watch::channel(false);
    let (unlock_scan, scan_holder) = hold_owner(owner.clone()).await;
    runtime.start(receiver).await;
    tokio::time::sleep(Duration::from_millis(180)).await;
    unlock_scan.send(()).unwrap();
    scan_holder.await.unwrap();
    tokio::time::timeout(Duration::from_millis(650), manifest.wait_for(|seen| *seen))
        .await
        .expect("archive selection must resume when the owner is released")
        .unwrap();

    let (unlock, holder) = hold_owner(owner).await;
    release_manifest.add_permits(1);
    tokio::time::timeout(Duration::from_secs(2), async {
        while store.manifest_readbacks.load(Ordering::SeqCst) == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(180)).await;
    unlock.send(()).unwrap();
    holder.await.unwrap();

    let reclaimed = tokio::time::timeout(Duration::from_millis(650), async {
        loop {
            let status = runtime.status(&chain.key).unwrap();
            if let Some(queue) = status.queue.filter(|queue| queue.archived_records == 1) {
                break (queue, status.archive_error);
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    runtime.close().await;
    let (queue, error) = reclaimed.expect("the verified receipt must survive the lock conflict");
    assert_eq!(queue.local_records, 0);
    assert!(error.is_empty());
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 1);
    assert_eq!(store.payload_gets.load(Ordering::SeqCst), 2);
    assert_eq!(store.manifest_readbacks.load(Ordering::SeqCst), 1);
    objects.abort();
    source.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn replay_resumes_when_the_first_archive_releases_local_quota() {
    use std::sync::Arc;

    let (mut h, _, server) = setup(48).await;
    h.cfg.config.history.solana_parallel_pages = Some(2);
    h.cfg.config.journal.request_timeout_ms = 5000;
    let store = Arc::new(ArchiveStore::default());
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 2).await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 10000;
    let (started, mut held_manifest) = tokio::sync::watch::channel(false);
    let release = Arc::new(tokio::sync::Semaphore::new(0));
    *store.manifest_gate.lock().unwrap() = Some(ManifestGate {
        from: 2,
        release: release.clone(),
        started,
    });

    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let full = wait_history(&url, |s| {
        s["queue"]["local_records"] == 2 && s["archive_error"] == "CHECKPOINT_REMOTE_PUT_STATUS"
    })
    .await;
    assert_eq!(full["queue"]["covered_ranges"][0]["to"], 2);
    assert_eq!(full["queue"]["archived_records"], 0);
    let initial: Value = baseline(&url).await.json().await.unwrap();

    store.manifest_writable.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(4), held_manifest.wait_for(|held| *held))
        .await
        .expect("the second archive must reach the manifest hold point")
        .unwrap();
    let resumed = wait_history_within(&url, Duration::from_secs(2), |s| {
        s["queue"]["records"] == 3 && s["queue"]["archived_records"] == 1
    })
    .await;
    assert_eq!(resumed["queue"]["local_records"], 2);
    assert!(
        resumed["queue"]["covered_ranges"][0]["to"]
            .as_u64()
            .unwrap()
            >= 3
    );
    let current: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(current["reference"], initial["reference"]);

    release.add_permits(1);
    wait_history(&url, |s| {
        s["queue"]["archived_records"]
            .as_u64()
            .is_some_and(|count| count >= 2)
    })
    .await;
    parser.close().await;
    http.abort();
    objects.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn archived_history_reclaims_one_page_only_after_verified_manifest_and_resumes() {
    use sha2::{Digest, Sha256};
    use std::sync::Arc;

    let (mut h, source, server) = setup(24).await;
    let store = Arc::new(ArchiveStore::default());
    let objects = serve_history_archive(&mut h.cfg, store.clone(), 1).await;
    let baseline_window_ms = 15_000;
    let archive_window = Duration::from_millis(baseline_window_ms);
    h.cfg.config.startup.max_baseline_age_ms = baseline_window_ms;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = baseline_window_ms;

    let first = Parser::new(h.cfg.clone()).unwrap();
    first.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&first, |s| s.phase == "LIVE").await;
    let (url, http) = api(&first).await;
    // The dense page's measured worker cooldown can outlast the default wait.
    let blocked = wait_history_within(&url, archive_window, |s| {
        s["archive_error"] == "CHECKPOINT_REMOTE_PUT_STATUS"
            && s["queue"]["source_status"] == "QUOTA_PAUSED"
    })
    .await;
    let q = &blocked["queue"];
    assert_eq!(q["local_records"], 1);
    assert_eq!(q["archived_records"], 0);
    assert_eq!(q["covered_ranges"][0]["to"], 99);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 1);
    assert_eq!(store.objects.lock().unwrap().len(), 1);
    let current = baseline(&url).await;
    assert!(
        current.status().is_success(),
        "{}",
        current.text().await.unwrap()
    );
    let receipt_path = format!(
        "/internal/chains/solana:localnet/history-archive/{}/{}/1/99",
        q["dataset_hash"].as_str().unwrap(),
        q["canonical_revision"]
    );
    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let before = client
        .get(format!("{url}{receipt_path}"))
        .send()
        .await
        .unwrap();
    assert_eq!(before.status(), reqwest::StatusCode::NOT_FOUND);
    before.bytes().await.unwrap();

    first.close().await;
    http.abort();
    let _ = http.await;
    drop(first);
    drop(c);
    store.manifest_writable.store(true, Ordering::SeqCst);
    source.head.store(101, Ordering::SeqCst);
    let recovered = Parser::new(h.cfg.clone()).unwrap();
    recovered.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 101));
    h.send_block(&c, 101, true).await;
    wait(&recovered, |s| s.phase == "LIVE").await;
    let (url, http) = api(&recovered).await;
    let source_reference: Value = baseline(&url).await.json().await.unwrap();
    let state = wait_history_within(&url, archive_window, |s| {
        s["queue"]["archived_records"] == 2
    })
    .await;
    let q = &state["queue"];
    assert_eq!(q["records"], 2);
    assert_eq!(q["local_records"], 0);
    assert_eq!(q["limits"]["max_records"], 1);
    assert_eq!(q["covered_ranges"][0]["from"], 1);
    assert_eq!(q["covered_ranges"][0]["to"], 100);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    let receipt: Value = client
        .get(format!("{url}{receipt_path}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let manifest = &receipt["manifest"];
    let digest = manifest["page_sha256"].as_str().unwrap();
    {
        let objects = store.objects.lock().unwrap();
        assert_eq!(objects.len(), 4);
        let payload = &objects[&format!("{digest}/page.json")];
        let raw_manifest = &objects[&format!("{digest}/manifest.json")];
        assert_eq!(hex::encode(Sha256::digest(payload)), digest);
        assert_eq!(
            hex::encode(Sha256::digest(raw_manifest)),
            receipt["manifest_sha256"]
        );
        assert_eq!(
            serde_json::from_slice::<Value>(raw_manifest).unwrap(),
            *manifest
        );
        let compact: Value = serde_json::from_slice(payload).unwrap();
        for block in compact["produced"].as_array().unwrap() {
            assert!(block.get("transactions").is_none());
        }
        let page = xone_solana_ingest::history_queue::HistoryPage::decode(payload).unwrap();
        assert_eq!((page.from, page.to, page.produced.len()), (1, 99, 2));
        assert!(page
            .produced
            .iter()
            .all(|block| block.transactions.is_array()));
        assert!(!page.historical_accounts_complete);
    }
    let after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(source_reference["reference"], after["reference"]);
    recovered.close().await;
    http.abort();
    let _ = http.await;
    drop(recovered);
    drop(c);

    // Rebuild the history index in a fresh state directory using only object-store pins.
    let mut pins = store
        .objects
        .lock()
        .unwrap()
        .iter()
        .filter(|(key, _)| key.ends_with("/manifest.json"))
        .map(|(_, raw)| {
            let manifest: Value = serde_json::from_slice(raw).unwrap();
            json!({"page_sha256":manifest["page_sha256"],
                   "manifest_sha256":hex::encode(Sha256::digest(raw))})
        })
        .collect::<Vec<_>>();
    assert_eq!(pins.len(), 2);
    pins.reverse();
    h.cfg.config.state.path = h.directory.0.join("cold-state").to_string_lossy().into();
    h.cfg.config.history.max_worker_share = 0.0;
    h.cfg.token = "cold-history-restore-test-token".into();
    source.head.store(102, Ordering::SeqCst);
    let (backup_url, backup, backup_server) =
        history_rpc(&h.cfg.config.chains[0].genesis_hash, "backup", 0).await;
    backup.head.store(102, Ordering::SeqCst);
    backup.large_archive_block.store(true, Ordering::SeqCst);
    h.cfg.config.chains[0].rpc_urls.push(backup_url);

    let cold = Parser::new(h.cfg.clone()).unwrap();
    cold.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 102));
    h.send_block(&c, 102, true).await;
    wait(&cold, |s| s.phase == "LIVE").await;
    let (url, http) = api(&cold).await;
    let restore_url = format!("{url}/internal/chains/solana:localnet/history-restore");
    let status_url = format!("{url}/internal/chains/solana:localnet/history-status");
    let initial = client
        .get(&status_url)
        .bearer_auth(&h.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(initial["queue"]["records"], 0);
    assert!(initial["queue"]["covered_ranges"]
        .as_array()
        .unwrap()
        .is_empty());
    let restore = |pages: Vec<Value>| {
        client
            .post(&restore_url)
            .bearer_auth(&h.cfg.token)
            .json(&json!({"pages":pages}))
    };
    assert_eq!(
        client
            .post(&restore_url)
            .json(&json!({"pages":pins}))
            .send()
            .await
            .unwrap()
            .status(),
        reqwest::StatusCode::UNAUTHORIZED
    );
    let not_paused = restore(pins.clone())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(not_paused["error"], "HISTORY_RESTORE_REQUIRES_PAUSED");
    client
        .post(&status_url)
        .bearer_auth(&h.cfg.token)
        .json(&json!({"paused":true}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();

    let mut incorrect = pins.clone();
    incorrect[1]["manifest_sha256"] = "0".repeat(64).into();
    let payload_gets = store.payload_gets.load(Ordering::SeqCst);
    let rejected = restore(incorrect)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(rejected["error"], "HISTORY_ARCHIVE_DIGEST");
    assert_eq!(store.payload_gets.load(Ordering::SeqCst), payload_gets);
    let oversized: Vec<_> = {
        let mut objects = store.objects.lock().unwrap();
        let real_digest = pins[0]["page_sha256"].as_str().unwrap();
        let real =
            serde_json::from_slice::<Value>(&objects[&format!("{real_digest}/manifest.json")])
                .unwrap();
        (0u64..5)
            .map(|index| {
                let digest = format!("{index:064x}");
                let mut manifest = real.clone();
                manifest["page_sha256"] = json!(digest);
                manifest["page_bytes"] = json!(16 << 20);
                let raw = serde_json::to_vec(&manifest).unwrap();
                let pin = json!({"page_sha256":digest,
                                 "manifest_sha256":hex::encode(Sha256::digest(&raw))});
                objects.insert(format!("{digest}/manifest.json"), raw);
                pin
            })
            .collect()
    };
    let rejected = restore(oversized)
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(rejected["error"], "HISTORY_ARCHIVE_MANIFEST");
    assert_eq!(store.payload_gets.load(Ordering::SeqCst), payload_gets);

    source.pending.send_replace(false);
    source.mode.store(60, Ordering::SeqCst);
    let conflicting = restore(pins.clone())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conflicting["error"], "HISTORY_RESTORE_CANONICAL_CONFLICT");
    assert!(backup.calls.lock().unwrap().is_empty());
    source.mode.store(78, Ordering::SeqCst);
    let conflicting_signatures = restore(pins.clone())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conflicting_signatures["error"], "HISTORY_RESTORE_SIGNATURE_CONFLICT");
    assert!(backup.calls.lock().unwrap().is_empty());
    source.mode.store(79, Ordering::SeqCst);
    let conflicting_metadata = restore(pins.clone())
        .send()
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(conflicting_metadata["error"], "HISTORY_RESTORE_TRANSACTION_CONFLICT");
    assert!(backup.calls.lock().unwrap().is_empty());
    let still_empty = client
        .get(&status_url)
        .bearer_auth(&h.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(still_empty["queue"]["records"], 0);
    assert_eq!(still_empty["queue"]["covered_ranges"], json!([]));

    // Use an unavailable source that leaves the subsequent restore's source
    // order intact. Rate limiting sets a cooldown across restore requests.
    source.mode.store(81, Ordering::SeqCst);
    backup.mode.store(59, Ordering::SeqCst);
    *store.restore_wave.lock().unwrap() = Some(Arc::new(tokio::sync::Barrier::new(2)));
    let result = restore(pins.clone())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["restored"], 2);
    assert_eq!(result["covered_ranges"][0]["from"], 1);
    assert_eq!(result["covered_ranges"][0]["to"], 100);
    let evidence_path = format!("{receipt_path}/restore-evidence");
    let evidence = client.get(format!("{url}{evidence_path}"))
        .bearer_auth(&h.cfg.token)
        .send().await.unwrap()
        .error_for_status().unwrap()
        .json::<Value>().await.unwrap();
    assert_eq!(evidence["manifest_sha256"], receipt["manifest_sha256"]);
    assert_eq!(evidence["finalized_head"]["slot"], 102);
    let block = evidence["blocks"].as_array().unwrap().iter()
        .find(|block| block["slot"] == 98).unwrap();
    assert_eq!(block["ordered_primary_signatures_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(block["transaction_projection_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(block["response_sha256"].as_str().unwrap().len(), 64);
    let witness = &evidence["sources"][block["source_fingerprint"].as_str().unwrap()];
    assert_eq!(witness["opening_response_sha256"].as_str().unwrap().len(), 64);
    assert_eq!(witness["closing_response_sha256"].as_str().unwrap().len(), 64);
    let mut slots: Vec<_> = backup
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "getBlock")
        .map(|r| r["params"][0].as_u64().unwrap())
        .collect();
    slots.sort_unstable();
    assert_eq!(slots, [98, 99, 100, 101, 102, 102]);
    store.restore_wave.lock().unwrap().take();
    // Both providers can verify the current finalized block. The backup
    // covers a pruned anchor first and an oversized response on the next restore.
    for (primary_mode, backup_mode, missing_slot) in [(76, 77, 100), (80, 76, 101)] {
        source.mode.store(primary_mode, Ordering::SeqCst);
        backup.mode.store(backup_mode, Ordering::SeqCst);
        source.calls.lock().unwrap().clear();
        backup.calls.lock().unwrap().clear();
        let repeated = restore(pins.clone())
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(repeated["restored"], 0);
        for (rpc, expected) in [
            (&source, vec![98, 99, 100, 101, 102, 102]),
            (&backup, vec![missing_slot, 102, 102]),
        ] {
            let mut slots = rpc.calls.lock().unwrap().iter()
                .filter(|call| call["method"] == "getBlock")
                .filter_map(|call| call["params"][0].as_u64())
                .collect::<Vec<_>>();
            slots.sort_unstable();
            assert_eq!(slots, expected);
        }
    }
    let rebuilt = client
        .get(format!("{url}{receipt_path}"))
        .bearer_auth(&h.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(rebuilt, receipt);
    let paused = client
        .get(&status_url)
        .bearer_auth(&h.cfg.token)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(paused["queue"]["local_records"], 0);
    assert_eq!(paused["queue"]["missing_ranges"][0]["from"], 101);
    assert_eq!(paused["queue"]["head"]["slot"], 102);
    assert_eq!(store.payload_puts.load(Ordering::SeqCst), 2);
    client
        .post(&status_url)
        .bearer_auth(&h.cfg.token)
        .json(&json!({"paused":false}))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap();
    cold.close().await;
    http.abort();
    let _ = http.await;
    drop(cold);
    drop(c);

    let call_count = source.calls.lock().unwrap().len();
    source.mode.store(0, Ordering::SeqCst);
    source.head.store(103, Ordering::SeqCst);
    h.cfg.config.history.max_worker_share = 0.15;
    h.cfg.token.clear();
    let resumed = Parser::new(h.cfg.clone()).unwrap();
    resumed.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 103));
    h.send_block(&c, 103, true).await;
    wait(&resumed, |s| s.phase == "LIVE").await;
    let (url, http) = api(&resumed).await;
    let state = wait_history(&url, |s| s["queue"]["covered_ranges"][0]["to"] == 102).await;
    assert_eq!(state["queue"]["covered_ranges"][0]["from"], 1);
    let persisted = client.get(format!("{url}{evidence_path}"))
        .send().await.unwrap()
        .error_for_status().unwrap()
        .json::<Value>().await.unwrap();
    assert_eq!(persisted, evidence);
    let ranges = source.calls.lock().unwrap()[call_count..]
        .iter()
        .filter(|r| r["method"] == "getBlocks")
        .map(|r| r["params"][0].as_u64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ranges.first(), Some(&101));
    assert!(ranges.iter().all(|&from| from >= 101));
    resumed.close().await;
    http.abort();
    objects.abort();
    backup_server.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_failover_refetches_the_whole_page_and_retains_the_dataset() {
    use xone_solana_ingest::{history_queue::*, store::Store};

    for mode in [10, 17, 4, 40, 41, 12, 13] {
        let (mut h, primary, primary_server) = setup(mode).await;
        let (backup_url, backup, backup_server) =
            history_rpc(&h.cfg.config.chains[0].genesis_hash, "backup", 0).await;
        h.cfg.config.chains[0].rpc_urls.push(backup_url.clone());
        h.cfg.config.journal.request_timeout_ms = 800;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let before: Value = baseline(&url).await.json().await.unwrap();
        let state = wait_history(&url, |s| s["queue"]["records"] == 1).await;
        let queue = &state["queue"];
        assert_eq!(queue["covered_ranges"][0]["from"], 1);
        assert_eq!(queue["covered_ranges"][0]["to"], 99);
        assert_eq!(queue["jobs"][0]["attempt"], 1);
        assert!(queue["page_slots_hint"].is_null());
        let chain = &h.cfg.config.chains[0];
        let registration = HistoryRegistration::new(
            &chain.key,
            &chain.genesis_hash,
            &chain.rpc_urls[0],
            true,
            HistoryLimits::default(),
        )
        .unwrap();
        assert_eq!(
            queue["dataset"]["source_fingerprint"],
            registration.source_fingerprint
        );
        let backup_fingerprint =
            xone_domain::hash(&("public-solana-rpc-history-v1", &backup_url)).unwrap();
        assert_eq!(queue["last_rpc_source_fingerprint"], backup_fingerprint);
        assert!(!queue.to_string().contains(&backup_url));
        let requested = |source: &PublicHistoryRpc| {
            source
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["method"] == "getBlocks")
                .map(|r| {
                    (
                        r["params"][0].as_u64().unwrap(),
                        r["params"][1].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(requested(&primary), [(1, 99)]);
        assert_eq!(requested(&backup), [(1, 99)]);
        assert!(primary
            .calls
            .lock()
            .unwrap()
            .iter()
            .all(|r| r["method"] != "getFirstAvailableBlock"));
        let after: Value = baseline(&url).await.json().await.unwrap();
        assert_eq!(before["reference"], after["reference"]);
        parser.close().await;
        http.abort();
        let _ = http.await;
        drop(parser);
        drop(c);

        {
            let db = std::sync::Arc::new(std::sync::Mutex::new(
                Store::open(
                    &h.directory.0.join("state/solana-localnet"),
                    &chain.owner_service,
                    chain.assignment_version,
                )
                .unwrap(),
            ));
            let q = HistoryQueue::open(db, registration).unwrap();
            let pages = q.pages(1).unwrap();
            let page = &pages[0];
            assert_eq!(
                page.rpc_source_fingerprint.as_deref(),
                Some(backup_fingerprint.as_str())
            );
            assert!(page
                .raw
                .iter()
                .all(
                    |r| serde_json::from_slice::<Value>(&r.response).unwrap()["test_source"]
                        == "backup"
                ));
        }

        if mode == 17 {
            primary.mode.store(0, Ordering::SeqCst);
            for source in [&primary, &backup] {
                source.head.store(101, Ordering::SeqCst);
            }
            let resumed = Parser::new(h.cfg.clone()).unwrap();
            resumed.start().await.unwrap();
            let c = h.connection().await;
            h.save_manifest(&h.manifest(&c, 101));
            h.send_block(&c, 101, true).await;
            wait(&resumed, |s| s.phase == "LIVE").await;
            let (url, http) = api(&resumed).await;
            let status = wait_history(&url, |s| s["queue"]["records"] == 2).await;
            assert_eq!(status["queue"]["dataset_hash"], queue["dataset_hash"]);
            assert_eq!(status["queue"]["covered_ranges"][0]["to"], 100);
            assert_eq!(requested(&primary), [(1, 99)]);
            assert_eq!(requested(&backup), [(1, 99), (100, 100)]);
            resumed.close().await;
            http.abort();
        }
        backup_server.abort();
        primary_server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pruned_prefix_stays_missing_while_the_finalized_suffix_commits() {
    for mode in [19, 20] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(1000, Ordering::SeqCst);
        source.first_available_block.store(998, Ordering::SeqCst);
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 1000));
        h.send_block(&c, 1000, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let expected_gap = json!({"from":1,"to":997,"reason":"HISTORY_SOURCE_RETENTION"});
        let state = wait_history(&url, |s| s["queue"]["records"] == 1).await;
        assert_eq!(state["queue"]["covered_ranges"][0]["from"], 998);
        assert_eq!(state["queue"]["covered_ranges"][0]["to"], 999);
        assert_eq!(state["queue"]["missing_ranges"], json!([expected_gap]));
        assert!(baseline(&url).await.status().is_success());
        let range_reads = || {
            source
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|r| r["method"] == "getBlocks")
                .map(|r| {
                    (
                        r["params"][0].as_u64().unwrap(),
                        r["params"][1].as_u64().unwrap(),
                    )
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(range_reads(), [(1, 128), (998, 999)]);
        parser.close().await;
        http.abort();
        let _ = http.await;
        drop(parser);
        drop(c);

        source.head.store(1001, Ordering::SeqCst);
        let restarted = Parser::new(h.cfg.clone()).unwrap();
        restarted.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 1001));
        h.send_block(&c, 1001, true).await;
        wait(&restarted, |s| s.phase == "LIVE").await;
        let (url, http) = api(&restarted).await;
        let resumed = wait_history(&url, |s| s["queue"]["records"] == 2).await;
        assert_eq!(resumed["queue"]["covered_ranges"][0]["from"], 998);
        assert_eq!(resumed["queue"]["covered_ranges"][0]["to"], 1000);
        assert_eq!(resumed["queue"]["missing_ranges"], json!([expected_gap]));
        assert_eq!(
            resumed["queue"]["dataset_hash"],
            state["queue"]["dataset_hash"]
        );
        assert_eq!(range_reads(), [(1, 128), (998, 999), (1000, 1000)]);
        restarted.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_retention_hint_above_the_bound_head_cannot_split_the_queue() {
    let (mut h, source, server) = setup(19).await;
    source.first_available_block.store(101, Ordering::SeqCst);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history(&url, |s| {
        s["queue"]["last_error"] == "HISTORY_RPC_PRUNED"
    })
    .await;
    assert_eq!(state["queue"]["covered_ranges"], json!([]));
    assert_eq!(state["queue"]["jobs"].as_array().unwrap().len(), 1);
    assert_eq!(state["queue"]["jobs"][0]["next"], 1);
    assert_eq!(
        state["queue"]["missing_ranges"],
        json!([{"from":1,"to":99,"reason":"HISTORY_RPC_PRUNED"}])
    );
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn conflicting_backup_signatures_cannot_advance_history() {
    let (mut h, _, primary) = setup(17).await;
    let (backup_url, _, backup) =
        history_rpc(&h.cfg.config.chains[0].genesis_hash, "backup", 13).await;
    h.cfg.config.chains[0].rpc_urls.push(backup_url);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history(&url, |s| {
        s["queue"]["last_error"] == "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
    })
    .await;
    assert_eq!(state["queue"]["records"], 0);
    assert_eq!(state["queue"]["jobs"][0]["next"], 1);
    assert!(state["queue"]["last_rpc_source_fingerprint"].is_null());
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    backup.abort();
    primary.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limited_history_retries_the_same_boundary_in_a_smaller_page() {
    let (mut h, source, server) = setup(10).await;
    // This fixture publishes one live bank and does not send heartbeats while history retries.
    h.cfg.config.startup.max_baseline_age_ms = 8000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 8000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let before: Value = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let status = wait_history(&url, |s| s["queue"]["records"] == 2).await;
    assert_eq!(status["queue"]["page_slots_hint"], 51);
    assert_eq!(status["queue"]["covered_ranges"][0]["from"], 1);
    assert_eq!(status["queue"]["covered_ranges"][0]["to"], 99);
    let ranges = source
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "getBlocks")
        .map(|r| {
            (
                r["params"][0].as_u64().unwrap(),
                r["params"][1].as_u64().unwrap(),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(ranges, [(1, 99), (1, 49), (50, 99)]);
    let after: Value = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(before["reference"], after["reference"]);
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn retry_after_delays_the_same_claim_without_shrinking_its_range() {
    let (mut h, source, server) = setup(42).await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 8000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history(&url, |s| {
        matches!(
            s["queue"]["last_error"].as_str(),
            Some("HISTORY_HTTP_RETRY_AFTER" | "HISTORY_HTTP_RATE_LIMIT")
        )
    })
    .await;
    assert_eq!(state["queue"]["last_error"], "HISTORY_HTTP_RETRY_AFTER");
    assert!(state["queue"]["page_slots_hint"].is_null());
    assert_eq!(state["queue"]["jobs"][0]["next"], 1);
    let baseline_before: Value = baseline(&url).await.json().await.unwrap();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(source.retry_after_responses.load(Ordering::SeqCst), 1);
    let cooling = history_status(&url).await;
    assert_eq!(cooling["queue"]["jobs"][0]["attempt"], 1);
    let state = wait_history(&url, |s| s["queue"]["records"] == 1).await;
    assert_eq!(state["queue"]["covered_ranges"][0]["to"], 99);
    assert_eq!(state["queue"]["jobs"][0]["attempt"], 2);
    let widths: Vec<_> = source
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|r| r["method"] == "getBlocks")
        .map(|r| {
            [
                r["params"][0].as_u64().unwrap(),
                r["params"][1].as_u64().unwrap(),
            ]
        })
        .collect();
    assert_eq!(widths, [[1, 99], [1, 99]]);
    let baseline_after: Value = baseline(&url).await.json().await.unwrap();
    assert_eq!(baseline_before["reference"], baseline_after["reference"]);
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cooling_history_source_leaves_the_backup_its_full_read_deadline() {
    let (mut h, primary, primary_task) = setup(44).await;
    let (url, backup, backup_task) =
        history_rpc(&h.cfg.config.chains[0].genesis_hash, "backup", 43).await;
    for source in [&primary, &backup] {
        source.head.store(130, Ordering::SeqCst);
    }
    h.cfg.config.chains[0].rpc_urls.push(url);
    h.cfg.config.journal.request_timeout_ms = 1600;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 8000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 130));
    h.send_block(&c, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let result = wait_history(&url, |s| s["queue"]["records"] == 2).await;
    assert_eq!(result["queue"]["covered_ranges"][0]["from"], 1);
    assert_eq!(result["queue"]["covered_ranges"][0]["to"], 129);
    assert_eq!(result["queue"]["jobs"][0]["attempt"], 2);
    let starts = |source: &PublicHistoryRpc| {
        source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|r| r["method"] == "getBlocks")
            .map(|r| r["params"][0].as_u64().unwrap())
            .collect::<Vec<_>>()
    };
    assert_eq!(starts(&primary), [1]);
    assert_eq!(starts(&backup), [1, 129]);
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    primary_task.abort();
    backup_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_source_that_recovers_during_an_attempt_can_finish_the_same_claim() {
    let (mut h, primary, primary_task) = setup(53).await;
    let (backup_url, backup, backup_task) =
        history_rpc(&h.cfg.config.chains[0].genesis_hash, "backup", 54).await;
    for source in [&primary, &backup] {
        source.head.store(130, Ordering::SeqCst);
    }
    let primary_url = h.cfg.config.chains[0].rpc_urls[0].clone();
    h.cfg.config.chains[0].rpc_urls.push(backup_url);
    h.cfg.config.journal.request_timeout_ms = 4500;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 8000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 130));
    h.send_block(&c, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let status = wait_history(&url, |s| {
        s["queue"]["records"] == 2 || s["queue"]["last_error"] == "HISTORY_HTTP_STATUS"
    })
    .await;
    assert_eq!(status["queue"]["records"], 2, "{status}");
    assert_eq!(status["queue"]["covered_ranges"][0]["to"], 129);
    assert_eq!(status["queue"]["jobs"][0]["attempt"], 2);
    assert_eq!(
        status["queue"]["last_rpc_source_fingerprint"],
        xone_domain::hash(&("public-solana-rpc-history-v1", &primary_url)).unwrap()
    );
    for source in [&primary, &backup] {
        let starts = source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["method"] == "getBlocks")
            .map(|request| request["params"][0].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(starts, [1, 129]);
    }
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    primary_task.abort();
    backup_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_history_pages_read_together_and_check_the_boundary_in_commit_order() {
    for mode in [45, 46] {
        let (mut h, source, server) = setup(mode).await;
        h.cfg.config.history.solana_parallel_pages = Some(2);
        h.cfg.config.history.solana_archive_max_pages = Some(3);
        h.cfg.config.journal.request_timeout_ms = 5000;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 8000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        tokio::time::timeout(
            Duration::from_secs(4),
            source.pending.subscribe().wait_for(|read| *read),
        )
        .await
        .expect("the later page should read its closing anchor while the first is held")
        .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        let before = wait_history(&url, |status| status["queue"].is_object()).await;
        assert_eq!(before["parallel_pages"], 2);
        assert_eq!(before["queue"]["records"], 1);
        assert_eq!(before["queue"]["covered_ranges"][0]["to"], 1);
        let mut running: Vec<_> = before["queue"]["jobs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|job| job["phase"] == "Running")
            .map(|job| job["next"].as_u64().unwrap())
            .collect();
        running.sort_unstable();
        assert_eq!(running, [2, 3]);
        source.release_first_page.add_permits(1);
        let after = wait_history(&url, |status| {
            status["queue"]["records"] == 3
                || status["queue"]["last_error"] == "HISTORY_ADJACENT_PAGE_CONFLICT"
        })
        .await;
        if mode == 46 {
            assert_eq!(after["queue"]["records"], 2);
            assert_eq!(after["queue"]["covered_ranges"][0]["to"], 2);
            assert_eq!(
                after["queue"]["last_error"],
                "HISTORY_ADJACENT_PAGE_CONFLICT"
            );
            assert!(after["queue"]["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|job| job["next"] == 3));
        } else {
            assert_eq!(after["queue"]["records"], 3);
            assert_eq!(after["queue"]["covered_ranges"][0]["from"], 1);
            assert_eq!(after["queue"]["covered_ranges"][0]["to"], 3);
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn larger_history_batch_obeys_local_quota_and_commits_in_slot_order() {
    let (mut h, source, server) = setup(55).await;
    h.cfg.config.history.solana_parallel_pages = Some(32);
    h.cfg.config.history.solana_archive_max_pages = Some(17);
    h.cfg.config.history.solana_archive_max_bytes = Some(272 << 20);
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(15_000);
    h.cfg.config.journal.request_timeout_ms = 15_000;
    h.cfg.config.startup.max_baseline_age_ms = 20_000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 20_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    tokio::time::timeout(
        Duration::from_secs(10),
        source.pending.subscribe().wait_for(|read| *read),
    )
    .await
    .expect("the sixteenth page must read its closing anchor while the first is held")
    .unwrap();
    let held = history_status(&url).await;
    assert_eq!(held["parallel_pages"], 32);
    assert_eq!(held["queue"]["records"], 1);
    assert_eq!(held["queue"]["covered_ranges"][0]["to"], 1);
    let mut running: Vec<_> = held["queue"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|job| job["phase"] == "Running")
        .map(|job| job["next"].as_u64().unwrap())
        .collect();
    running.sort_unstable();
    assert!(running.into_iter().eq(2..=17));
    source.release_first_page.add_permits(1);
    let complete = wait_history_within(&url, Duration::from_secs(10), |s| {
        s["queue"]["records"] == 17
    })
    .await;
    assert_eq!(complete["queue"]["covered_ranges"][0]["to"], 17);
    assert_eq!(complete["queue"]["missing_ranges"][0]["from"], 18);
    let calls = source.calls.lock().unwrap().clone();
    let shared = complete["shared_closing_head_reads"].as_u64().unwrap() as usize;
    for method in ["getGenesisHash", "getSlot", "getBlock"] {
        let count = calls
            .iter()
            .filter(|call| {
                call["method"] == method
                    && (method != "getBlock"
                        || (call["params"][0] == 100
                            && call["params"][1]["transactionDetails"] == "none"))
            })
            .count();
        // The held first page must use a fresh close after its siblings.
        assert!(count >= 5, "{method} anchor reads");
        // Two seed checks, one shared opening, and sixteen logical closes.
        assert_eq!(count + shared, 19, "{method} anchor reads");
    }
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn first_retry_of_the_oldest_timed_out_parallel_page_gets_its_own_batch() {
    let (mut h, source, server) = setup(56).await;
    h.cfg.config.history.solana_parallel_pages = Some(4);
    h.cfg.config.history.solana_archive_max_bytes = Some(160 << 20);
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(350);
    // Keep the single fixture bank fresh through both waits for the retry and repair.
    h.cfg.config.startup.max_baseline_age_ms = 15_000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 15_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let before: Value = baseline(&url)
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        source.pending.subscribe().wait_for(|retry| *retry),
    )
    .await
    .expect("the earliest gap should retry after its first deadline")
    .unwrap();

    let held = history_status(&url).await;
    assert_eq!(held["queue"]["records"], 4);
    assert_eq!(held["replay_parallel_pages"], 4);
    assert_eq!(held["queue"]["covered_ranges"][0]["to"], 1);
    assert_eq!(held["queue"]["covered_ranges"][1]["from"], 3);
    assert_eq!(held["queue"]["covered_ranges"][1]["to"], 5);
    let running: Vec<_> = held["queue"]["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|job| job["phase"] == "Running")
        .map(|job| job["next"].as_u64().unwrap())
        .collect();
    assert_eq!(running, [2]);
    source.release_first_page.add_permits(1);
    let repaired = wait_history(&url, |s| s["queue"]["records"] == 5).await;
    assert_eq!(repaired["queue"]["covered_ranges"][0]["to"], 5);
    let response = baseline(&url).await;
    assert!(
        response.status().is_success(),
        "oldest-page retry lost the baseline: {}",
        response.text().await.unwrap()
    );
    let after: Value = response.json().await.unwrap();
    assert_eq!(before["reference"], after["reference"]);
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn multiple_rpc_deadlines_reduce_replay_concurrency_until_clean_batches_settle() {
    let (mut h, _, server) = setup(67).await;
    h.cfg.config.history.solana_parallel_pages = Some(4);
    h.cfg.config.history.solana_archive_max_bytes = Some(160 << 20);
    h.cfg.config.history.solana_archive_max_pages = Some(16);
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(400);
    h.cfg.config.startup.max_baseline_age_ms = 20_000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 20_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let reduced = wait_history(&url, |s| s["replay_parallel_pages"] == 2).await;
    assert_eq!(reduced["parallel_pages"], 4);
    assert_eq!(reduced["queue"]["covered_ranges"][0]["to"], 1);
    assert_eq!(reduced["queue"]["covered_ranges"][1]["from"], 4);
    assert_eq!(reduced["queue"]["covered_ranges"][1]["to"], 5);
    let resumed = wait_history_within(&url, Duration::from_secs(12), |s| {
        s["replay_parallel_pages"].as_u64().unwrap() >= 3
    })
    .await;
    assert!(
        resumed["queue"]["covered_ranges"][0]["to"]
            .as_u64()
            .unwrap()
            > 5
    );
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_widens_when_another_observed_slot_fits_both_page_budgets() {
    for (mode, expected_end, width) in [(64, 4, 2), (65, 3, 1)] {
        let (mut h, source, server) = setup(mode).await;
        h.cfg.config.history.solana_archive_max_pages = Some(3);
        h.cfg.config.journal.request_timeout_ms = 5000;
        h.cfg.config.startup.max_baseline_age_ms = 25_000;
        h.cfg.config.history.solana_rpc_read_timeout_ms = Some(15_000);
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 25_000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        // This spans several turns under the shared worker's 15% budget,
        // including cooldown after each large page.
        let state = wait_history_within(&url, Duration::from_secs(20), |s| {
            s["queue"]["records"] == 3
        })
        .await;
        let queue = &state["queue"];
        assert_eq!(queue["covered_ranges"][0]["from"], 1);
        assert_eq!(
            queue["covered_ranges"][0]["to"], expected_end,
            "mode={mode}"
        );
        assert_eq!(queue["jobs"][0]["next"], expected_end + 1);
        assert_eq!(queue["page_slots_hint"], width);
        let ranges: Vec<_> = source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call["method"] == "getBlocks")
            .map(|call| {
                (
                    call["params"][0].as_u64().unwrap(),
                    call["params"][1].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(ranges, [(1, 99), (1, 1), (2, 2), (3, expected_end)]);
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_reads_one_more_slot_when_the_budget_cannot_fit_two() {
    let (mut h, source, server) = setup(66).await;
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    h.cfg.config.journal.request_timeout_ms = 5000;
    h.cfg.config.startup.max_baseline_age_ms = 20_000;
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(15_000);
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 15_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history_within(&url, Duration::from_secs(10), |s| {
        s["queue"]["records"] == 1
    })
    .await;
    let queue = &state["queue"];
    assert_eq!(queue["covered_ranges"][0]["to"], 3);
    assert_eq!(queue["jobs"][0]["next"], 4);
    assert_eq!(queue["jobs"][0]["attempt"], 1);
    let mut full_slots: Vec<_> = source
        .calls
        .lock()
        .unwrap()
        .iter()
        .filter(|call| {
            call["method"] == "getBlock" && call["params"][1]["transactionDetails"] == "full"
        })
        .map(|call| call["params"][0].as_u64().unwrap())
        .collect();
    full_slots.sort_unstable();
    assert_eq!(full_slots, [1, 2, 3]);
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn singleton_history_proves_the_successor_while_reading_the_block() {
    for mode in [61, 62, 68] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(130, Ordering::SeqCst);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.journal.request_timeout_ms = 3500;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 6000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 130));
        h.send_block(&c, 130, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;

        tokio::time::timeout(
            Duration::from_secs(2),
            source.pending.subscribe().wait_for(|proved| *proved),
        )
        .await
        .expect("the successor header should be requested while the full block is held")
        .unwrap();
        assert_eq!(source.bound_head_reads.load(Ordering::SeqCst), 1);
        source.release_first_page.add_permits(1);

        let state = wait_history(&url, |s| {
            s["queue"]["records"] == 1
                || s["queue"]["last_error"] == "HISTORY_CANONICAL_HEAD_CHANGED"
        })
        .await;
        assert_eq!(source.bound_head_reads.load(Ordering::SeqCst), 2);
        let queue = &state["queue"];
        if mode != 62 {
            assert_eq!(queue["records"], 1);
            assert_eq!(queue["covered_ranges"][0]["from"], 1);
            assert_eq!(queue["covered_ranges"][0]["to"], 128);
            assert_eq!(queue["jobs"][0]["next"], 129);
        } else {
            assert_eq!(queue["records"], 0);
            assert_eq!(queue["jobs"][0]["next"], 1);
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn final_history_wave_proves_its_successor_and_keeps_a_shorter_prefix() {
    for mode in [69, 70] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(130, Ordering::SeqCst);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.history.solana_rpc_read_timeout_ms = Some(5000);
        h.cfg.config.startup.max_baseline_age_ms = 8000;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 8000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 130));
        h.send_block(&c, 130, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;

        tokio::time::timeout(Duration::from_secs(2), source.block_wave.wait())
            .await
            .expect("all four block views must start before the successor lookup");
        assert!(tokio::time::timeout(
            Duration::from_millis(100),
            source.pending.subscribe().wait_for(|started| *started),
        )
        .await
        .is_err());
        source.release_other_blocks.add_permits(3);

        tokio::time::timeout(
            Duration::from_secs(2),
            source.pending.subscribe().wait_for(|started| *started),
        )
        .await
        .expect("a complete-page successor lookup must start while the final block is held")
        .unwrap();
        assert_eq!(source.bound_head_reads.load(Ordering::SeqCst), 1);
        source.release_first_page.add_permits(1);

        let state = wait_history(&url, |s| s["queue"]["records"] == 1).await;
        let end = if mode == 69 { 128 } else { 127 };
        assert_eq!(state["queue"]["covered_ranges"][0]["from"], 1);
        assert_eq!(state["queue"]["covered_ranges"][0]["to"], end);
        assert_eq!(state["queue"]["jobs"][0]["next"], end + 1);
        assert_eq!(source.bound_head_reads.load(Ordering::SeqCst), 2);
        let expected = if mode == 69 {
            vec![129]
        } else {
            vec![129, 128]
        };
        {
            let calls = source.calls.lock().unwrap();
            let lookups = calls
                .iter()
                .filter(|r| r["method"] == "getBlocksWithLimit")
                .map(|r| r["params"][0].as_u64().unwrap())
                .collect::<Vec<_>>();
            assert_eq!(lookups, expected);
        }
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_read_deadline_can_exceed_the_journal_request_timeout() {
    for read_timeout in [None, Some(2000)] {
        let (mut h, source, server) = setup(43).await;
        source.head.store(130, Ordering::SeqCst);
        h.cfg.config.journal.request_timeout_ms = 700;
        h.cfg.config.history.solana_rpc_read_timeout_ms = read_timeout;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 8000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 130));
        h.send_block(&c, 130, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let status = wait_history(&url, |status| {
            status["queue"]["records"] == 2
                || status["queue"]["last_error"] == "HISTORY_SOURCE_DEADLINE"
        })
        .await;
        assert_eq!(status["rpc_read_timeout_ms"], read_timeout.unwrap_or(700));
        if read_timeout.is_some() {
            assert_eq!(status["queue"]["records"], 2);
            assert_eq!(status["queue"]["covered_ranges"][0]["to"], 129);
        } else {
            assert_eq!(status["queue"]["records"], 1);
            assert_eq!(status["queue"]["covered_ranges"][0]["to"], 128);
            assert_eq!(status["queue"]["last_error"], "HISTORY_SOURCE_DEADLINE");
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn parallel_history_pages_use_distinct_available_sources_and_can_fall_back() {
    for backup_mode in [49, 50] {
        let (mut h, primary, primary_task) = setup(48).await;
        let chain = &h.cfg.config.chains[0];
        let (backup_url, backup, backup_task) =
            history_rpc(&chain.genesis_hash, "backup", backup_mode).await;
        let primary_url = chain.rpc_urls[0].clone();
        h.cfg.config.history.solana_rpc_urls.insert(
            chain.key.clone(),
            vec![primary_url.clone(), backup_url.clone()],
        );
        h.cfg.config.history.solana_parallel_pages = Some(2);
        h.cfg.config.history.solana_archive_max_pages = Some(3);
        h.cfg.config.journal.request_timeout_ms = 5000;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 8000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let status = wait_history(&url, |s| s["queue"]["records"] == 3).await;
        assert_eq!(status["queue"]["covered_ranges"][0]["to"], 3);
        let page_starts = |source: &PublicHistoryRpc| {
            let mut starts = source
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["method"] == "getBlocks")
                .map(|request| request["params"][0].as_u64().unwrap())
                .filter(|&slot| slot >= 2)
                .collect::<Vec<_>>();
            starts.sort_unstable();
            starts
        };
        assert_eq!(page_starts(&backup), [2]);
        let genesis_reads = |source: &PublicHistoryRpc| {
            source
                .calls
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request["method"] == "getGenesisHash")
                .count()
        };
        let shared = status["shared_closing_head_reads"].as_u64().unwrap() as usize;
        if backup_mode == 49 {
            assert_eq!(page_starts(&primary), [3]);
            assert_eq!(shared, 0);
            assert_eq!(genesis_reads(&primary), 4);
            assert_eq!(genesis_reads(&backup), 2);
        } else {
            assert_eq!(page_starts(&primary), [2, 3]);
            // Both pages can share the close once the backup retries on
            // the primary. Each source still supplies its own receipts.
            assert!(shared <= 1);
            assert_eq!(genesis_reads(&primary) + shared, 5);
            assert_eq!(genesis_reads(&backup), 1);
        }
        assert_eq!(
            status["queue"]["last_rpc_source_fingerprint"],
            xone_domain::hash(&("public-solana-rpc-history-v1", &primary_url)).unwrap()
        );
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        primary_task.abort();
        backup_task.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_reproves_the_prefix_before_committing_already_read_blocks() {
    for mode in [25, 26, 27] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(103, Ordering::SeqCst);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.journal.request_timeout_ms = if mode == 27 { 900 } else { 5000 };
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 5000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 103));
        h.send_block(&c, 103, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let state = wait_history(&url, |s| {
            s["queue"]["records"] == 1
                || s["queue"]["last_error"] == "HISTORY_ENUMERATION_INCOMPLETE"
        })
        .await;
        let queue = &state["queue"];
        if mode == 26 {
            assert_eq!(queue["last_error"], "HISTORY_ENUMERATION_INCOMPLETE");
            assert_eq!(queue["records"], 0);
            assert_eq!(queue["jobs"][0]["next"], 1);
        } else {
            assert_eq!(queue["records"], 1);
            assert_eq!(queue["covered_ranges"][0]["to"], 99);
            assert_eq!(queue["jobs"][0]["next"], 100);
            assert_eq!(queue["jobs"][0]["attempt"], 1);
        }
        {
            let requests = source.calls.lock().unwrap();
            let enumerations: Vec<_> = requests
                .iter()
                .filter(|r| r["method"] == "getBlocks")
                .map(|r| r["params"][1].as_u64().unwrap())
                .collect();
            assert_eq!(enumerations, [102, 99]);
            let mut bodies: Vec<_> = requests
                .iter()
                .filter(|r| {
                    r["method"] == "getBlock" && r["params"][1]["transactionDetails"] == "full"
                })
                .map(|r| r["params"][0].as_u64().unwrap())
                .collect();
            bodies.sort_unstable();
            assert_eq!(bodies, [98, 99]);
            assert!(requests
                .iter()
                .any(|r| r["method"] == "getBlocksWithLimit" && r["params"][0] == 100));
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_proves_the_retained_prefix_when_the_unused_tail_is_unavailable() {
    let (mut h, source, server) = setup(57).await;
    source.head.store(131, Ordering::SeqCst);
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    h.cfg.config.journal.request_timeout_ms = 5000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 5000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 131));
    h.send_block(&c, 131, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history(&url, |s| {
        s["queue"]["records"] == 1 || s["queue"]["last_error"] == "HISTORY_HTTP_STATUS"
    })
    .await;
    let queue = &state["queue"];
    assert_eq!(queue["records"], 1, "{queue}");
    assert_eq!(queue["covered_ranges"][0]["from"], 1);
    assert_eq!(queue["covered_ranges"][0]["to"], 99);
    assert_eq!(queue["jobs"][0]["next"], 100);
    assert_eq!(queue["jobs"][0]["attempt"], 1);
    {
        let requests = source.calls.lock().unwrap();
        let successor_requests = requests
            .iter()
            .filter(|request| request["method"] == "getBlocksWithLimit")
            .map(|request| request["params"][0].as_u64().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(successor_requests, [100]);
    }
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_pipelines_within_a_wave_and_across_a_committed_boundary() {
    for (mode, head, use_backup) in [
        (72, 103, false),
        (73, 130, false),
        (74, 130, false),
        (74, 130, true),
    ] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(head, Ordering::SeqCst);
        let backup = if use_backup {
            let chain = &mut h.cfg.config.chains[0];
            let (url, source, task) = history_rpc(&chain.genesis_hash, "backup", 73).await;
            source.head.store(head, Ordering::SeqCst);
            chain.rpc_urls.push(url);
            Some((source, task))
        } else {
            None
        };
        h.cfg.config.history.solana_archive_max_pages = Some(if mode == 72 { 1 } else { 2 });
        h.cfg.config.history.solana_rpc_read_timeout_ms = Some(8000);
        h.cfg.config.startup.max_baseline_age_ms = 15000;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 15000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, head));
        h.send_block(&c, head, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        tokio::time::timeout(
            Duration::from_secs(4),
            source.pending.subscribe().wait_for(|started| *started),
        )
        .await
        .expect("a later slot must start while the earlier read is held")
        .unwrap();
        source.release_first_page.add_permits(1);
        let state = wait_history(&url, |sample| {
            let q = &sample["queue"];
            match mode {
                72 => q["records"] == 1,
                73 => q["records"] == 2,
                74 if use_backup => q["records"] == 2,
                _ => q["last_error"] == "HISTORY_ADJACENT_PAGE_CONFLICT",
            }
        })
        .await;
        let queue = &state["queue"];
        let covered = &queue["covered_ranges"][0];
        assert_eq!(covered["from"], 1);
        assert_eq!(
            covered["to"],
            match mode {
                72 => 102,
                73 => 129,
                74 if use_backup => 129,
                _ => 128,
            }
        );
        let reads = source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| {
                call["method"] == "getBlock"
                    && call["params"][1]["transactionDetails"] == "full"
                    && call["params"][0] == (if mode == 72 { 5 } else { 129 })
            })
            .count();
        assert_eq!(
            reads, 1,
            "one downloaded block should serve the verified page"
        );
        if let Some((backup, task)) = backup {
            assert!(backup.calls.lock().unwrap().iter().any(|call| {
                call["method"] == "getBlock"
                    && call["params"][0] == 129
                    && call["params"][1]["transactionDetails"] == "full"
            }));
            task.abort();
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_commits_the_proven_prefix_before_a_stalled_tail_uses_the_read_deadline() {
    let (mut h, source, server) = setup(71).await;
    source.head.store(103, Ordering::SeqCst);
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(8000);
    h.cfg.config.startup.max_baseline_age_ms = 10000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 10000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 103));
    h.send_block(&c, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;

    tokio::time::timeout(
        Duration::from_secs(2),
        source.pending.subscribe().wait_for(|started| *started),
    )
    .await
    .expect("the tail block request must start")
    .unwrap();
    let state = tokio::time::timeout(Duration::from_secs(4), async {
        wait_history(&url, |snapshot| snapshot["queue"]["records"] == 1).await
    })
    .await
    .expect("the verified prefix must commit before the tail's full read deadline");
    let queue = &state["queue"];
    assert_eq!(queue["covered_ranges"][0]["from"], 1);
    assert_eq!(queue["covered_ranges"][0]["to"], 98);
    assert_eq!(queue["jobs"][0]["next"], 99);
    assert_eq!(queue["jobs"][0]["attempt"], 1);
    {
        let calls = source.calls.lock().unwrap();
        assert!(calls
            .iter()
            .any(|call| call["method"] == "getBlocksWithLimit" && call["params"][0] == 99));
        assert_eq!(
            calls
                .iter()
                .filter(|call| call["method"] == "getBlock"
                    && call["params"][0] == 103
                    && call["params"][1]["transactionDetails"] == "none")
                .count(),
            2
        );
    }
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_retries_the_first_unread_slot_on_the_backup_after_committing_a_prefix() {
    let (mut h, primary, primary_task) = setup(71).await;
    let chain = &h.cfg.config.chains[0];
    let primary_url = chain.rpc_urls[0].clone();
    let (backup_url, backup, backup_task) = history_rpc(&chain.genesis_hash, "backup", 63).await;
    h.cfg.config.history.solana_rpc_urls.insert(
        chain.key.clone(),
        vec![primary_url.clone(), backup_url.clone()],
    );
    for source in [&primary, &backup] {
        source.head.store(103, Ordering::SeqCst);
    }
    h.cfg.config.history.solana_archive_max_pages = Some(2);
    h.cfg.config.history.solana_rpc_read_timeout_ms = Some(8000);
    h.cfg.config.startup.max_baseline_age_ms = 15000;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 15000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 103));
    h.send_block(&c, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;

    let source_hash = |url| xone_domain::hash(&("public-solana-rpc-history-v1", url)).unwrap();
    let first = wait_history(&url, |state| state["queue"]["records"] == 1).await;
    assert_eq!(first["queue"]["covered_ranges"][0]["to"], 98);
    assert_eq!(first["queue"]["jobs"][0]["next"], 99);
    assert_eq!(
        first["queue"]["jobs"][0]["deferred_rpc_source_fingerprint"],
        source_hash(&primary_url)
    );
    // The timed-out portion of the primary read is charged to the shared
    // worker. The next claim can only start after that turn's cooldown.
    tokio::time::timeout(
        Duration::from_secs(12),
        backup.pending.subscribe().wait_for(|listed| *listed),
    )
    .await
    .expect("the next claim should start its enumeration on the backup")
    .unwrap();
    backup.release_first_page.add_permits(1);

    let final_state = wait_history(&url, |state| state["queue"]["records"] == 2).await;
    assert_eq!(final_state["queue"]["covered_ranges"][0]["to"], 102);
    assert_eq!(
        final_state["queue"]["last_rpc_source_fingerprint"],
        source_hash(&backup_url)
    );
    assert!(final_state["queue"]["jobs"][0]["deferred_rpc_source_fingerprint"].is_null());
    let full_reads_at_gap = |source: &PublicHistoryRpc| {
        source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request["method"] == "getBlock"
                    && request["params"][0] == 99
                    && request["params"][1]["transactionDetails"] == "full"
            })
            .count()
    };
    assert_eq!(full_reads_at_gap(&primary), 1);
    assert_eq!(full_reads_at_gap(&backup), 1);
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    primary_task.abort();
    backup_task.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_preserves_contiguous_block_evidence_when_a_parallel_read_times_out() {
    for mode in [28, 29, 30, 31] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(103, Ordering::SeqCst);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.journal.request_timeout_ms = 900;
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 5000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 103));
        h.send_block(&c, 103, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let state = wait_history(&url, |s| {
            s["queue"]["records"] == 1
                || s["queue"]["last_error"] == "HISTORY_SOURCE_DEADLINE"
                || s["queue"]["last_error"] == "HISTORY_SUCCESSOR_UNKNOWN"
        })
        .await;
        let queue = &state["queue"];
        let requests = source.calls.lock().unwrap().clone();
        let enumerations: Vec<_> = requests
            .iter()
            .filter(|r| r["method"] == "getBlocks")
            .map(|r| r["params"][1].as_u64().unwrap())
            .collect();
        if matches!(mode, 28 | 30) {
            assert_eq!(queue["records"], 1, "{queue}");
            assert_eq!(queue["covered_ranges"][0]["to"], 98);
            assert_eq!(queue["jobs"][0]["next"], 99);
            assert_eq!(queue["jobs"][0]["attempt"], 1);
            assert_eq!(enumerations, [102, 98]);
            assert!(requests
                .iter()
                .any(|r| { r["method"] == "getBlocksWithLimit" && r["params"][0] == 99 }));
        } else if mode == 29 {
            assert_eq!(queue["last_error"], "HISTORY_SOURCE_DEADLINE");
            assert_eq!(queue["records"], 0);
            assert_eq!(queue["jobs"][0]["next"], 1);
            assert_eq!(enumerations, [102]);
        } else {
            assert_eq!(queue["last_error"], "HISTORY_SUCCESSOR_UNKNOWN");
            assert_eq!(queue["records"], 0);
            assert_eq!(queue["jobs"][0]["next"], 1);
            assert!(requests
                .iter()
                .any(|r| { r["method"] == "getBlocksWithLimit" && r["params"][0] == 99 }));
            assert!(!requests
                .iter()
                .any(|r| { r["method"] == "getBlock" && r["params"][0] == 100 }));
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_preserves_only_the_proven_prefix_on_parallel_read_errors() {
    for (mode, expected_end, error) in [
        // The provider cooldown also blocks the follow-up prefix witness.
        (32, None, "HISTORY_HTTP_RETRY_AFTER"),
        (34, Some(98), "HISTORY_HTTP_STATUS"),
        (35, Some(99), "HISTORY_HTTP_STATUS"),
        (33, None, "HISTORY_HTTP_STATUS"),
        (36, Some(98), "HISTORY_RPC_UNAVAILABLE"),
        (37, Some(98), "HISTORY_RPC_UNAVAILABLE"),
        (38, Some(98), "HISTORY_RPC_UNAVAILABLE"),
        (39, None, "HISTORY_RPC_UNKNOWN"),
    ] {
        let (mut h, source, server) = setup(mode).await;
        source.head.store(103, Ordering::SeqCst);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 103));
        h.send_block(&c, 103, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let state = wait_history(&url, |s| {
            s["queue"]["records"] == 1 || s["queue"]["last_error"] == error
        })
        .await;
        let queue = &state["queue"];
        let requests = source.calls.lock().unwrap().clone();
        let enumerations: Vec<_> = requests
            .iter()
            .filter(|request| request["method"] == "getBlocks")
            .map(|request| request["params"][1].as_u64().unwrap())
            .collect();
        if let Some(end) = expected_end {
            assert_eq!(queue["records"], 1, "mode {mode}: {queue}");
            assert_eq!(queue["covered_ranges"][0]["from"], 1);
            assert_eq!(queue["covered_ranges"][0]["to"], end);
            assert_eq!(queue["jobs"][0]["next"], end + 1);
            assert_eq!(queue["jobs"][0]["attempt"], 1);
            assert_eq!(enumerations, [102, end]);
            assert!(requests.iter().any(|request| {
                request["method"] == "getBlock"
                    && request["params"][0] == end + 1
                    && request["params"][1]["transactionDetails"] == "none"
            }));
        } else {
            assert_eq!(queue["records"], 0);
            assert_eq!(queue["last_error"], error);
            assert_eq!(queue["jobs"][0]["next"], 1);
            assert_eq!(enumerations, [102]);
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn oversized_history_wave_keeps_the_first_block_without_replaying_it() {
    for mode in [51, 52, 75] {
        let (mut h, source, server) = setup(mode).await;
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.journal.request_timeout_ms = 5000;
        if mode == 75 {
            h.cfg.config.journal.max_payload_bytes = 4 << 20;
        }
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 8000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let status = wait_history_within(&url, Duration::from_secs(8), |status| {
            status["queue"]["records"] == 1
                || status["queue"]["last_error"] == "HISTORY_PAGE_BUDGET"
                || status["queue"]["last_error"] == "HISTORY_RESPONSE_BUDGET"
        })
        .await;
        let queue = &status["queue"];
        assert_eq!(queue["records"], 1, "mode {mode}: {queue}");
        assert_eq!(
            queue["covered_ranges"],
            json!([{"from":1,"to":98,"reason":"PUBLIC_FINALIZED_TRANSACTIONS_META_RAW_V1"}])
        );
        assert_eq!(queue["jobs"][0]["next"], 99);
        assert_eq!(queue["jobs"][0]["attempt"], 1);
        let mut full_reads: Vec<_> = source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request["method"] == "getBlock"
                    && request["params"][1]["transactionDetails"] == "full"
            })
            .map(|request| request["params"][0].as_u64().unwrap())
            .collect();
        full_reads.sort_unstable();
        assert_eq!(full_reads, [98, 99]);
        let opening_and_closing_heads = source
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|request| {
                request["method"] == "getBlock"
                    && request["params"][0] == 100
                    && request["params"][1]["transactionDetails"] == "none"
            })
            .count();
        assert_eq!(opening_and_closing_heads, if mode == 52 { 3 } else { 2 });
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dense_block_history_respects_the_configured_payload_limit() {
    for payload_limit in [16 << 20, 4 << 20] {
        let (mut h, _, server) = setup(24).await;
        h.cfg.config.journal.max_payload_bytes = payload_limit;
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg
            .config
            .yellowstone
            .get_mut("solana:localnet")
            .unwrap()
            .idle_timeout_ms = 5000;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let state = wait_history(&url, |s| {
            s["queue"]["records"] == 1 || s["queue"]["last_error"] == "HISTORY_RESPONSE_BUDGET"
        })
        .await;
        if payload_limit > 4 << 20 {
            assert_eq!(state["queue"]["records"], 1);
            assert_eq!(state["queue"]["covered_ranges"][0]["to"], 99);
            assert!(state["queue"]["bytes"].as_u64().unwrap() > 4 << 20);
        } else {
            assert_eq!(state["queue"]["records"], 0);
            assert_eq!(state["queue"]["missing_ranges"][0]["from"], 1);
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_page_overlaps_opening_enumeration_and_checks_both_head_waves() {
    let (mut h, source, server) = setup(21).await;
    h.cfg.config.history.solana_archive_max_pages = Some(1);
    source.head.store(130, Ordering::SeqCst);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 130));
    h.send_block(&c, 130, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let state = wait_history(&url, |s| s["queue"]["records"] == 1).await;
    assert_eq!(state["queue"]["covered_ranges"][0]["from"], 1);
    assert_eq!(state["queue"]["covered_ranges"][0]["to"], 128);
    {
        let calls = source.calls.lock().unwrap();
        assert_eq!(calls.len(), 15);
        assert!(calls[..4].iter().all(|r| matches!(
            r["method"].as_str().unwrap(),
            "getGenesisHash" | "getSlot" | "getBlocks"
        ) || r["params"][0] == 130));
        let evidence = &calls[4..12];
        for slot in 98..=100 {
            for details in ["full", "signatures"] {
                assert_eq!(
                    evidence
                        .iter()
                        .filter(|call| call["method"] == "getBlock"
                            && call["params"][0] == slot
                            && call["params"][1]["transactionDetails"] == details)
                        .count(),
                    1
                );
            }
        }
        let successor_calls: Vec<_> = evidence
            .iter()
            .filter(|call| call["params"][0] == 129)
            .collect();
        assert_eq!(successor_calls.len(), 2);
        assert!(successor_calls
            .iter()
            .any(|call| call["method"] == "getBlocksWithLimit"));
        assert!(successor_calls
            .iter()
            .any(|call| call["method"] == "getBlock"
                && call["params"][1]["transactionDetails"] == "none"));
        assert!(calls[12..].iter().all(|r| matches!(
            r["method"].as_str().unwrap(),
            "getGenesisHash" | "getSlot"
        ) || r["params"][0] == 130));
    }
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wrong_identity_future_and_unknown_history_never_advance_or_block_online() {
    for mode in [1, 2, 3, 6, 7, 9, 12, 13, 14, 22, 47] {
        let (mut h, source, server) = setup(mode).await;
        let parser = Parser::new(h.cfg.clone()).unwrap();
        parser.start().await.unwrap();
        let c = h.connection().await;
        h.save_manifest(&h.manifest(&c, 100));
        h.send_block(&c, 100, true).await;
        wait(&parser, |s| s.phase == "LIVE").await;
        let (url, http) = api(&parser).await;
        let state = wait_history(&url, |s| {
            s["queue"]["source_status"] == "UNKNOWN_OR_UNAVAILABLE"
        })
        .await;
        assert_eq!(state["queue"]["records"], 0);
        assert_eq!(state["queue"]["jobs"][0]["next"], 1);
        if matches!(mode, 1 | 47) {
            assert_eq!(state["queue"]["last_error"], "HISTORY_GENESIS_MISMATCH");
            assert!(source.calls.lock().unwrap().iter().all(|request| {
                !matches!(
                    request["params"][1]["transactionDetails"].as_str(),
                    Some("full" | "signatures")
                ) && request["method"] != "getBlocksWithLimit"
            }));
        } else if mode == 12 || mode == 13 {
            assert_eq!(
                state["queue"]["last_error"],
                "HISTORY_TRANSACTION_SIGNATURE_MISMATCH"
            );
        } else if mode == 14 {
            assert_eq!(
                state["queue"]["last_error"],
                "HISTORY_TRANSACTION_SIGNATURE_EVIDENCE_MISSING"
            );
        } else if mode == 22 {
            assert_eq!(
                state["queue"]["last_error"],
                "HISTORY_CANONICAL_HEAD_CHANGED"
            );
        }
        assert!(baseline(&url).await.status().is_success());
        parser.close().await;
        http.abort();
        server.abort();
    }
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn paused_disabled_and_slow_history_do_not_hold_online_actor_or_close() {
    let (mut h, source, server) = setup(4).await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let mut pending = source.pending.subscribe();
    tokio::time::timeout(Duration::from_secs(3), pending.wait_for(|p| *p))
        .await
        .unwrap()
        .unwrap();
    assert!(baseline(&url).await.status().is_success());
    tokio::time::timeout(Duration::from_millis(500), parser.tick())
        .await
        .unwrap();
    let pause = reqwest::Client::new()
        .post(format!(
            "{url}/internal/chains/solana:localnet/history-status"
        ))
        .json(&json!({"paused":true}))
        .send()
        .await
        .unwrap();
    assert!(pause.status().is_success());
    assert!(baseline(&url).await.status().is_success());
    tokio::time::timeout(Duration::from_secs(2), parser.close())
        .await
        .unwrap();
    http.abort();
    server.abort();
    let (mut h, source, server) = setup(0).await;
    h.cfg.config.history.enabled = false;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 100));
    h.send_block(&c, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(source.calls.lock().unwrap().is_empty());
    parser.close().await;
    server.abort();
}

#[test]
fn all_chains_share_wallclock_quota_and_zero_share_is_disabled() {
    use xone_solana_ingest::history_runtime::HistoryScheduler;
    let start = std::time::Instant::now();
    let finish = start + Duration::from_millis(100);
    let mut scheduler = HistoryScheduler::new(0.25).unwrap();
    scheduler.finish(start, finish);
    assert!(scheduler.delay(finish) >= Duration::from_millis(566));
    assert!(!scheduler
        .delay(finish + Duration::from_millis(500))
        .is_zero());
    assert!(scheduler
        .delay(finish + Duration::from_millis(567))
        .is_zero());
    assert!(!HistoryScheduler::new(0.0).unwrap().delay(start).is_zero());
    assert!(HistoryScheduler::new(f64::NAN).is_err());
    assert!(HistoryScheduler::new(f64::INFINITY).is_err());
    let mut tiny = HistoryScheduler::new(1e-300).unwrap();
    tiny.finish(start, finish);
    assert_eq!(tiny.delay(finish), Duration::MAX);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dedicated_history_rpc_wait_does_not_delay_the_next_page() {
    let (mut h, source, server) = setup(27).await;
    source.head.store(103, Ordering::SeqCst);
    let chain = &mut h.cfg.config.chains[0];
    h.cfg.config.history.solana_rpc_urls.insert(
        chain.key.clone(),
        std::mem::replace(&mut chain.rpc_urls, vec!["http://127.0.0.2:8899/".into()]),
    );
    h.cfg.config.history.solana_dedicated_rpc_pacing = true;
    h.cfg.config.history.solana_archive_max_pages = Some(2);
    h.cfg.config.journal.request_timeout_ms = 900;
    let stream = h.cfg.config.yellowstone.get_mut(&chain.key).unwrap();
    stream.endpoint = stream.endpoint.replace("127.0.0.1", "localhost");
    stream.idle_timeout_ms = 5000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, 103));
    h.send_block(&c, 103, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let status = wait_history_within(&url, Duration::from_secs(3), |s| {
        s["queue"]["records"] == 2 && s["last_turn_elapsed_ms"].as_u64().unwrap_or(0) >= 500
    })
    .await;
    assert_eq!(status["solana_dedicated_rpc_pacing"], true);
    assert!(
        status["last_work_ms"].as_u64().unwrap()
            < status["last_turn_elapsed_ms"].as_u64().unwrap() / 2
    );
    assert!(status["cooldown_ms"].as_u64().unwrap() < 500);
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn history_chains_progress_and_pause_independently() {
    use std::sync::{Arc, Mutex};
    use xone_solana_ingest::{history_runtime::HistoryRuntime, store::Store};

    for (pause, page_budget) in [(false, 3), (true, 1)] {
        let mut h = Harness::new().await;
        h.cfg.config.history.enabled = true;
        h.cfg.config.history.max_worker_share = 0.15;
        h.cfg.config.history.solana_parallel_pages = Some(page_budget);
        h.cfg.config.history.solana_archive_max_pages = Some(1);
        h.cfg.config.journal.request_timeout_ms = 5000;
        let original = h.cfg.config.chains[0].clone();
        let (slow, fast) = ("solana:alpha-local", "solana:beta-local");
        let (slow_url, slow_source, slow_rpc) =
            history_rpc(&original.genesis_hash, "slow", 63).await;
        let (fast_url, fast_source, fast_rpc) =
            history_rpc(&original.genesis_hash, "fast", 63).await;
        let mut stores = BTreeMap::new();
        h.cfg.config.chains.clear();
        for (key, url) in [(slow, slow_url), (fast, fast_url)] {
            let mut chain = original.clone();
            chain.key = key.into();
            chain.rpc_urls = vec![url];
            let owner = Store::open(
                &h.directory.0.join(key.replace(':', "-")),
                &chain.owner_service,
                chain.assignment_version,
            )
            .unwrap();
            stores.insert(key.to_owned(), Arc::new(Mutex::new(owner)));
            h.cfg.config.chains.push(chain);
        }
        let runtime = HistoryRuntime::new(&h.cfg, &stores).unwrap();
        let slow_status = runtime.status(slow).unwrap();
        let fast_status = runtime.status(fast).unwrap();
        assert_eq!(slow_status.max_worker_share, 0.15);
        assert_eq!(
            slow_status.chain_worker_share + fast_status.chain_worker_share,
            0.15
        );
        assert_eq!(
            (slow_status.parallel_pages, fast_status.parallel_pages),
            (page_budget - page_budget / 2, 1)
        );
        let publish_history_baseline = |key: &str| {
            let mut snapshot = owner_baseline::snapshot(xone_observability::now_ms());
            snapshot.reference.block.chain_key = key.into();
            snapshot.pools[0].chain_key = key.into();
            snapshot.reference.scope_hash = xone_domain::scope_hash(&snapshot.pools).unwrap();
            snapshot.history_gaps.push(xone_domain::Gap {
                from: 1,
                to: 99,
                reason: "HEAD_FIRST_CURRENT_BANK_BASELINE".into(),
            });
            stores[key].lock().unwrap().publish_baseline(snapshot).unwrap();
        };
        publish_history_baseline(slow);
        let (stop, receiver) = tokio::sync::watch::channel(false);
        runtime.start(receiver).await;
        tokio::time::timeout(
            Duration::from_secs(2),
            slow_source.pending.subscribe().wait_for(|reading| *reading),
        )
        .await
        .expect("the slow chain must acquire a permit and start reading")
        .unwrap();
        publish_history_baseline(fast);
        if pause {
            // With one process-wide permit, pausing the in-flight read must
            // return its permit before the other chain can start.
            assert_eq!(runtime.status(fast).unwrap().available_process_pages, 0);
            assert!(!*fast_source.pending.borrow());
            runtime.pause(slow, true).await.unwrap();
        }
        tokio::time::timeout(
            Duration::from_secs(2),
            fast_source.pending.subscribe().wait_for(|reading| *reading),
        )
        .await
        .expect("the fast chain must start when a process-wide permit is available")
        .unwrap();
        fast_source.release_first_page.add_permits(1);
        let fast_queue = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                let status = runtime.status(fast).unwrap();
                if let Some(queue) = status
                    .queue
                    .filter(|q| q.records == 1 && status.last_turn_elapsed_ms > 0)
                {
                    break queue;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fast chain must commit its first claim despite the slow chain");
        assert_eq!(fast_queue.covered_ranges[0].to, 99);
        assert_eq!(fast_queue.jobs[0].attempt, 1);
        assert_eq!(fast_queue.dataset.unwrap().chain_key, fast);
        let slow_status = runtime.status(slow).unwrap();
        if !pause {
            assert_eq!(slow_status.last_turn_elapsed_ms, 0);
        }
        let slow_queue = slow_status.queue.unwrap();
        assert_eq!(slow_queue.records, 0);
        assert_eq!(slow_queue.paused, pause);
        assert_eq!(slow_queue.dataset.unwrap().chain_key, slow);
        drop(stop);
        runtime.close().await;
        slow_rpc.abort();
        fast_rpc.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_parent_stop_sender_releases_the_history_worker() {
    use xone_solana_ingest::{history_runtime::HistoryRuntime, store::Store};
    let (h, _, server) = setup(0).await;
    let chain = &h.cfg.config.chains[0];
    let db = std::sync::Arc::new(std::sync::Mutex::new(
        Store::open(
            &h.directory.0.join("history-drop"),
            &chain.owner_service,
            chain.assignment_version,
        )
        .unwrap(),
    ));
    let stores = BTreeMap::from([(chain.key.clone(), db)]);
    let runtime = HistoryRuntime::new(&h.cfg, &stores).unwrap();
    let weak = std::sync::Arc::downgrade(&runtime);
    let (stop, receiver) = tokio::sync::watch::channel(false);
    runtime.start(receiver).await;
    tokio::time::timeout(Duration::from_millis(500), async {
        while runtime.status(&chain.key).unwrap().runtime_error != "HISTORY_WAITING_BASELINE" {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the history worker must be running before its parent closes");
    drop(stop);
    drop(runtime);
    let finished = tokio::time::timeout(Duration::from_millis(500), async {
        while weak.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .is_ok();
    if let Some(runtime) = weak.upgrade() {
        runtime.close().await;
    }
    server.abort();
    assert!(
        finished,
        "a closed parent stop channel must terminate, not spin and retain the owner DB"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn billion_slot_gap_uses_bounded_produced_slot_pages_after_online_is_live() {
    let (mut h, source, server) = setup(0).await;
    let head = 1_000_000_100u64;
    source.head.store(head, Ordering::SeqCst);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    assert_eq!(c.request.from_slot, None);
    h.save_manifest(&h.manifest(&c, head));
    h.send_block(&c, head, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let status = wait_history(&url, |s| {
        s["queue"]["records"].as_u64().is_some_and(|n| n > 0)
    })
    .await;
    assert_eq!(status["queue"]["jobs"].as_array().unwrap().len(), 1);
    assert!(status["queue"]["jobs"][0]["next"].as_u64().unwrap() >= 129);
    assert!(baseline(&url).await.status().is_success());
    {
        let calls = source.calls.lock().unwrap();
        assert!(calls
            .iter()
            .filter(|r| r["method"] == "getBlocks")
            .all(|r| r["params"][1].as_u64().unwrap() - r["params"][0].as_u64().unwrap() < 128));
        assert!(calls
            .iter()
            .filter(|r| r["method"] == "getBlock" && r["params"][1]["transactionDetails"] == "full")
            .all(|r| r["params"][0].as_u64().unwrap() >= 98));
    }
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sparse_page_tail_requires_a_real_public_successor_header() {
    let (mut h, source, server) = setup(8).await;
    let head = 1_000_000_100u64;
    source.head.store(head, Ordering::SeqCst);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, head));
    h.send_block(&c, head, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let status = wait_history(&url, |s| s["queue"]["records"] == 1).await;
    assert_eq!(status["queue"]["covered_ranges"][0]["to"], 128);
    assert!(source
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|r| r["method"] == "getBlocksWithLimit"
            && r["params"][0] == 129
            && r["params"][1] == 1));
    assert!(source
        .calls
        .lock()
        .unwrap()
        .iter()
        .any(|r| r["method"] == "getBlock"
            && r["params"][0] == 150
            && r["params"][1]["transactionDetails"] == "none"));
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dense_page_tail_rejects_a_conflicting_successor_before_advancing() {
    let (mut h, source, server) = setup(11).await;
    h.cfg
        .config
        .yellowstone
        .get_mut("solana:localnet")
        .unwrap()
        .idle_timeout_ms = 5000;
    let head = 200;
    source.head.store(head, Ordering::SeqCst);
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = h.connection().await;
    h.save_manifest(&h.manifest(&c, head));
    h.send_block(&c, head, true).await;
    wait(&parser, |s| s.phase == "LIVE").await;
    let (url, http) = api(&parser).await;
    let status = wait_history(&url, |s| {
        s["queue"]["source_status"] == "UNKNOWN_OR_UNAVAILABLE"
            || s["queue"]["records"].as_u64().is_some_and(|n| n > 0)
    })
    .await;
    assert_eq!(status["queue"]["records"], 0);
    assert_eq!(status["queue"]["jobs"][0]["next"], 1);
    assert_eq!(status["queue"]["last_error"], "HISTORY_COVERAGE_UNKNOWN");
    assert!(baseline(&url).await.status().is_success());

    source.mode.store(0, Ordering::SeqCst);
    let status = wait_history(&url, |s| {
        s["queue"]["records"].as_u64().is_some_and(|n| n > 0)
    })
    .await;
    assert_eq!(status["queue"]["covered_ranges"][0]["from"], 1);
    assert!(status["queue"]["covered_ranges"][0]["to"].as_u64().unwrap() >= 128);
    assert!(baseline(&url).await.status().is_success());
    parser.close().await;
    http.abort();
    server.abort();
}
