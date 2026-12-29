//! Actual normal Parser, RocksDB and tonic gRPC, driven by an independent local
//! bank fixture. No supplier, token, live validator or mainnet access is required.
#![allow(dead_code)]
use crate::{
    bank_manifest::*,
    owner_baseline::normal_bank,
    rpc::Account,
    service::Parser,
    stream::*,
    yellowstone::{RawCodec, SubscribeRequest},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use prost::Message;
use serde_json::json;
use std::{
    collections::BTreeMap,
    convert::Infallible,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::atomic::{AtomicU64, Ordering},
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};
use tonic::codegen::{http, Service};
use xone_config::ConfigSnapshot;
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
    delay_next: Arc<std::sync::atomic::AtomicBool>,
    connection_count: Arc<AtomicU64>,
}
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
            service.connection_count.fetch_add(1, Ordering::AcqRel);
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
            if service.delay_next.swap(false, Ordering::AcqRel) {
                tokio::time::sleep(Duration::from_millis(600)).await;
            }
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
    delay_next: Arc<std::sync::atomic::AtomicBool>,
    connection_count: Arc<AtomicU64>,
}
impl Harness {
    async fn new() -> Self {
        let directory = Temp::new();
        let (chain, accounts) = normal_bank::archive();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (send, connections) = tokio::sync::mpsc::channel(8);
        let delay_next = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_delay = delay_next.clone();
        let connection_count = Arc::new(AtomicU64::new(0));
        let server_count = connection_count.clone();
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(Geyser { connections: send, delay_next: server_delay, connection_count: server_count })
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
            "proto_commit":PROJECTION_SCHEMA_COMMIT,"allow_loopback_plaintext":true,"connect_timeout_ms":500,"idle_timeout_ms":30000,"wal_ack_timeout_ms":1000,"reconnect_delay_ms":20,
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
            delay_next,
            connection_count,
        }
    }
    async fn connection(&mut self) -> Connection {
        tokio::time::timeout(Duration::from_secs(30), self.connections.recv())
            .await
            .unwrap()
            .unwrap()
    }
    fn delay_next_subscription(&self) {
        self.delay_next.store(true, Ordering::Release);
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

/// Publish the first bank on whichever subscription actually survives the
/// client's connect deadline. The fixture may have accepted a connection
/// before tonic finishes the subscription, in which case that connection is
/// already unusable when the parser retries.
async fn first_live_bank(h: &mut Harness, parser: &Parser, slot: u64) -> Connection {
    first_live_bank_at(h, parser, slot, None).await
}

async fn first_live_bank_at(
    h: &mut Harness,
    parser: &Parser,
    slot: u64,
    timestamp_ms: Option<u64>,
) -> Connection {
    let mut connection = h.connection().await;
    loop {
        let mut manifest = h.manifest(&connection, slot);
        if let Some(timestamp_ms) = timestamp_ms {
            manifest.timestamp_ms = timestamp_ms;
        }
        h.save_manifest(&manifest);
        h.send_block(&connection, slot, true).await;
        let live = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if parser.stream_status("solana:localnet").is_ok_and(|status| {
                    status.phase == "LIVE" && status.published_bank_slot == Some(slot)
                }) {
                    return true;
                }
                tokio::select! {
                    next = h.connections.recv() => {
                        connection = next.expect("fixture connection channel closed");
                        break false;
                    }
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("first bank did not become live");
        if live {
            return connection;
        }
    }
}

#[tokio::test]
async fn first_live_bank_takes_over_after_subscription_deadline() {
    let mut h = Harness::new().await;
    h.delay_next_subscription();
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _connection = first_live_bank(&mut h, &parser, 100).await;
    assert!(h.connection_count.load(Ordering::Acquire) >= 2);
    assert!(parser.stream_status("solana:localnet").is_ok_and(|status| {
        status.phase == "LIVE" && status.published_bank_slot == Some(100)
    }));
    parser.close().await;
}
fn clean_status(parser: &Parser, live: &super::StreamStatus, key: &str) -> super::StreamStatus {
    let mut clean = live.clone();
    if let Some(publication) = clean.last_live_publication.as_mut() {
        publication.epoch = *parser.bank_signals[key].borrow();
    }
    clean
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

#[tokio::test]
async fn scope_replay_repair_allows_a_new_live_bank() {
    let mut h = Harness::new().await;
    let key = "solana:localnet";
    h.cfg.config.yellowstone.get_mut(key).unwrap().idle_timeout_ms = 30_000;
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    {
        let store = parser.stores[key].lock().unwrap();
        assert!(store.persisted_snapshot().unwrap().is_none());
        store.db.put(b"online/current", b"invalid-json").unwrap();
    }
    parser.start().await.unwrap();
    wait(&parser, |s| s.last_error == "ROCKSDB_STATE_CORRUPT").await;
    assert!(!parser.stream_status(key).unwrap().session_committed);
    assert_eq!(parser.current(key).unwrap_err().0, "CHAIN_NOT_READY");
    assert!(h.connections.try_recv().is_err());

    // Restore the initial empty store without restarting the parser.
    parser.stores[key].lock().unwrap().db.delete(b"online/current").unwrap();
    let connection = h.connection().await;
    h.save_manifest(&h.manifest(&connection, 100));
    h.send_block(&connection, 100, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(100)).await;
    let live = parser.stream_status(key).unwrap();
    assert!(live.session_committed);
    assert_eq!(live.session_id, connection.session);
    assert!(live.last_error.is_empty());
    let current = parser.checked_current(key).await.unwrap();
    assert_eq!(current.reference.block.number_or_slot, 100);
    assert_eq!(current.reference.block.hash, blockhash(100));
    parser.close().await;
}

#[tokio::test]
async fn retained_bank_publication_is_explicit_and_guarded() {
    let mut h = Harness::new().await;
    // Keep the session and retained Bank valid while the second Harness starts below.
    h.cfg.config.yellowstone.get_mut("solana:localnet").unwrap().idle_timeout_ms = 30_000;
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    let mut parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let live = parser.stream_status(key).unwrap();
    let old = parser.checked_current(key).await.unwrap().reference;
    let _actor = parser.chain_actors[key].lock().await;
    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
        status.pending_scope_session = Some("warming".into());
    });

    let retained = parser.retained_publication(key).await.unwrap();
    assert_eq!(retained.reference, old);
    let response = super::baseline(
        super::State(parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap_err();
    assert_eq!(response.0, super::StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(response.1.0["error"], "CHAIN_NOT_READY");
    assert_eq!(response.1.0["publication"]["kind"], "BANK");
    assert_eq!(response.1.0["publication"]["publishedRef"], serde_json::to_value(&old).unwrap());

    let snapshot = parser.stores[key].lock().unwrap().current().unwrap();
    let mut prepared_child = snapshot.clone();
    prepared_child.reference.block.number_or_slot += 1;
    prepared_child.reference.block.parent_hash = old.block.hash.clone();
    prepared_child.reference.block.hash = blockhash(101);
    prepared_child.reference.journal_seq += 1;
    prepared_child.reference.online_generation += 1;
    let prepared = xone_kafka_transport::Unit {
        normalized_facts: None,
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: prepared_child,
    };
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(b"online/prepared", serde_json::to_vec(&prepared).unwrap())
        .unwrap();
    assert!(parser.retained_publication(key).await.is_ok(), "ordinary prepared child");
    let mut invalid_child = snapshot;
    invalid_child.reference.block.number_or_slot += 2;
    invalid_child.reference.block.parent_hash = old.block.hash.clone();
    invalid_child.reference.block.hash = "prepared-gap".into();
    invalid_child.reference.journal_seq += 2;
    invalid_child.reference.online_generation += 2;
    let invalid = xone_kafka_transport::Unit {
        normalized_facts: None,
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: invalid_child,
    };
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(b"online/prepared", serde_json::to_vec(&invalid).unwrap())
        .unwrap();
    assert!(parser.retained_publication(key).await.is_err(), "prepared non-successor");
    parser.stores[key].lock().unwrap().db.delete(b"online/prepared").unwrap();
    assert!(parser.retained_publication(key).await.is_ok(), "prepared restored");

    drop(_actor);
    h.save_manifest(&h.manifest(&connection, 101));
    h.send_block(&connection, 101, true).await;
    wait(&parser, |status| status.phase == "LIVE" && status.published_bank_slot == Some(101)).await;
    let child = parser.checked_current(key).await.unwrap().reference;
    let child_live = parser.stream_status(key).unwrap();
    assert!(parser.retained_publication(key).await.is_err(), "LIVE has no pending publication");
    let super::Json(snapshot) = super::baseline(
        super::State(parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap();
    assert_eq!(snapshot.reference, child);
    parser.stream_update(key, |status| {
        *status = child_live.clone();
        status.phase = "CHECKPOINTING_BANK".into();
        status.complete_bank_slot = Some(102);
    });
    assert_eq!(parser.retained_publication(key).await.unwrap().reference, child);
    let stale = live.last_live_publication.clone();
    parser.stream_update(key, |status| {
        *status = child_live.clone();
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(102);
        status.last_live_publication = stale;
    });
    assert!(parser.retained_publication(key).await.is_err(), "stale LIVE record");

    for case in [
        "error", "session", "source", "catalog", "wal", "target", "incomplete", "phase",
        "missing", "expired", "nonchild", "reorg",
    ] {
        let clean = clean_status(&parser, &live, key);
        parser.stream_update(key, |status| {
            *status = clean.clone();
            status.phase = "PUBLISHING_BANK".into();
            status.complete_bank_slot = Some(101);
        });
        assert!(parser.retained_publication(key).await.is_ok(), "clean {case}");
        parser.stream_update(key, |status| {
            *status = clean.clone();
            status.phase = "PUBLISHING_BANK".into();
            status.complete_bank_slot = Some(101);
            match case {
                "error" => status.last_error = "BANK_FAILED".into(),
                "session" => {
                    status.session_id.push('x');
                }
                "source" => {
                    status.source_id.push('x');
                }
                "catalog" => {
                    status.catalog_identity.push('x');
                }
                "wal" => status.wal_generation += 1,
                "target" => status.complete_bank_slot = Some(102),
                "incomplete" => status.complete_bank_slot = None,
                "phase" => status.phase = "STOPPED".into(),
                "missing" => status.last_live_publication = None,
                "expired" => {}
                "nonchild" => status.last_live_publication.as_mut().unwrap().reference.journal_seq += 10,
                "reorg" => status
                    .last_live_publication
                    .as_mut()
                    .unwrap()
                    .reference
                    .block
                    .hash = "fork".into(),
                _ => {}
            }
        });
        if case == "expired" {
            tokio::time::sleep(Duration::from_millis(3)).await;
            std::sync::Arc::make_mut(&mut parser.config).config.startup.max_baseline_age_ms = 1;
        }
        assert!(parser.retained_publication(key).await.is_err(), "{case}");
        let response = super::baseline(
            super::State(parser.clone()),
            super::HeaderMap::new(),
            super::Path(key.into()),
        )
        .await
        .unwrap_err();
        if case == "uncertain" {
            assert_eq!(response.0, super::StatusCode::SERVICE_UNAVAILABLE);
        } else {
            assert_eq!(response.1.0["error"], "CHAIN_NOT_READY", "{case}");
        }
        assert!(response.1.0.get("publication").is_none(), "{case}");
        if case == "expired" {
            std::sync::Arc::make_mut(&mut parser.config).config.startup.max_baseline_age_ms = 30_000;
        }
    }
    let mut uncertain_harness = Harness::new().await;
    uncertain_harness.cfg.config.startup.max_baseline_age_ms = 30_000;
    uncertain_harness.cfg.config.yellowstone.get_mut("solana:localnet").unwrap().idle_timeout_ms = 30_000;
    let uncertain_parser = Parser::new(uncertain_harness.cfg.clone()).unwrap();
    uncertain_parser.start().await.unwrap();
    let uncertain_connection = uncertain_harness.connection().await;
    uncertain_harness.save_manifest(&uncertain_harness.manifest(&uncertain_connection, 100));
    uncertain_harness.send_block(&uncertain_connection, 100, true).await;
    wait(&uncertain_parser, |status| {
        status.phase == "LIVE" && status.published_bank_slot == Some(100)
    })
    .await;
    uncertain_parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
    });
    assert!(uncertain_parser.retained_publication(key).await.is_ok(), "clean uncertain");
    uncertain_parser.stores[key].lock().unwrap().mark_uncertain();
    assert!(uncertain_parser.retained_publication(key).await.is_err(), "uncertain");
    let response = super::baseline(
        super::State(uncertain_parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap_err();
    assert_eq!(response.0, super::StatusCode::SERVICE_UNAVAILABLE);
    assert!(response.1.0.get("publication").is_none());
    uncertain_parser.close().await;
    parser.stream_update(key, |status| {
        *status = clean_status(&parser, &live, key);
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
    });
    assert!(parser.retained_publication(key).await.is_ok(), "clean revoked");
    parser.stream_stop.send_replace(true);
    assert!(parser.retained_publication(key).await.is_err(), "stopped");
    parser.stream_stop.send_replace(false);
    assert!(parser.retained_publication(key).await.is_ok(), "restored stopped");
    parser.cancel_bank_wait(key);
    assert!(parser.retained_publication(key).await.is_err(), "revoked");
    parser.stream_update(key, |status| *status = live.clone());
    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
    });
    assert!(parser.retained_publication(key).await.is_err(), "revoked then restored");
    parser.close().await;
}

#[tokio::test]
async fn retained_child_rejects_scope_changed_successor() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let _actor = parser.chain_actors[key].lock().await;
    let old = parser.checked_current(key).await.unwrap().reference;
    let mut successor = parser.stores[key].lock().unwrap().current().unwrap();
    successor.reference.block.number_or_slot = 101;
    successor.reference.block.parent_hash = old.block.hash.clone();
    successor.reference.block.hash = "scope-child".into();
    successor.reference.journal_seq = old.journal_seq + 1;
    successor.reference.online_generation = old.online_generation + 1;
    successor.reference.scope_hash.push('x');
    assert!(!crate::owner_scope::retained_scope_child(
        &old,
        &successor.reference,
        101,
    ));
    drop(_actor);
    parser.close().await;
}

#[tokio::test]
async fn retained_scope_direct_guards_reject_each_invalid_owner_state() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let reference = parser.checked_current(key).await.unwrap().reference;
    parser.stream_update(key, |s| {
        s.phase = "PUBLISHING_BANK".into();
        s.complete_bank_slot = Some(101);
    });
    let identity = h.cfg.config.chains[0].genesis_hash.clone();
    let check = || {
        parser.stores[key]
            .lock()
            .unwrap()
            .check_retained_scope(&reference, 101, &identity)
    };

    assert!(check().is_ok(), "clean retained scope");
    let child = {
        let mut snapshot = parser.stores[key].lock().unwrap().current().unwrap();
        snapshot.reference.block.number_or_slot = 101;
        snapshot.reference.block.parent_hash = reference.block.hash.clone();
        snapshot.reference.block.hash = blockhash(101);
        snapshot.reference.journal_seq += 1;
        snapshot.reference.online_generation += 1;
        xone_kafka_transport::Unit {
            normalized_facts: None,
            kind: "ONLINE_SCOPE_REVOKED".into(),
            snapshot,
        }
    };
    {
        let store = parser.stores[key].lock().unwrap();
        store
            .db
            .put(b"online/prepared", serde_json::to_vec(&child).unwrap())
            .unwrap();
    }
    assert!(check().is_err(), "revocation prepared unit");
    parser.stores[key].lock().unwrap().db.delete(b"online/prepared").unwrap();
    assert!(check().is_ok(), "restore after prepared mutation");

    let authority_key = b"scope/embedded-authority";
    let authority = parser.stores[key].lock().unwrap().db.get(authority_key).unwrap().unwrap();
    let mut expired: serde_json::Value = serde_json::from_slice(&authority).unwrap();
    expired["until"] = serde_json::json!(0);
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(authority_key, serde_json::to_vec(&expired).unwrap())
        .unwrap();
    assert!(check().is_err(), "expired authority");
    parser.stores[key].lock().unwrap().db.put(authority_key, authority).unwrap();
    assert!(check().is_ok(), "restore after authority mutation");

    let ledger_key = b"scope/ledger-v1";
    let ledger = parser.stores[key].lock().unwrap().db.get(ledger_key).unwrap().unwrap();
    let mut generation_gap: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
    generation_gap["fence"]["generation"] = serde_json::json!(reference.online_generation + 2);
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(ledger_key, serde_json::to_vec(&generation_gap).unwrap())
        .unwrap();
    assert!(check().is_err(), "fence generation gap");
    parser.stores[key].lock().unwrap().db.put(ledger_key, ledger.clone()).unwrap();
    assert!(check().is_ok(), "restore after fence mutation");

    let mut failed_job: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
    let job = failed_job["jobs"].as_object_mut().unwrap().values_mut().next().unwrap();
    job["job"]["phase"] = serde_json::json!("Failed");
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(ledger_key, serde_json::to_vec(&failed_job).unwrap())
        .unwrap();
    assert!(check().is_err(), "failed job phase");
    parser.stores[key].lock().unwrap().db.put(ledger_key, ledger.clone()).unwrap();
    assert!(check().is_ok(), "restore after job mutation");

    let mut expired_attempt: serde_json::Value = serde_json::from_slice(&ledger).unwrap();
    let job = expired_attempt["jobs"].as_object_mut().unwrap().values_mut().next().unwrap();
    job["job"]["phase"] = serde_json::json!("Restoring");
    job["job"]["attempt"] = serde_json::json!(2);
    job["deadline"] = serde_json::json!(0);
    parser.stores[key]
        .lock()
        .unwrap()
        .db
        .put(ledger_key, serde_json::to_vec(&expired_attempt).unwrap())
        .unwrap();
    assert!(check().is_err(), "updated attempt past deadline");
    parser.stores[key].lock().unwrap().db.put(ledger_key, ledger).unwrap();
    assert!(check().is_ok(), "restore after deadline mutation");
    parser.close().await;
}

#[tokio::test]
async fn retained_publication_covers_issue_begin_prepare_and_apply_gates() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let old = parser.checked_current(key).await.unwrap().reference;
    let (gate_tx, mut gate_rx) = tokio::sync::mpsc::unbounded_channel();
    parser
        .publish_test_gate
        .lock()
        .unwrap()
        .replace(std::sync::Arc::new(move |stage| {
            let gate_tx = gate_tx.clone();
            Box::pin(async move {
                let (release_tx, release_rx) = tokio::sync::oneshot::channel();
                gate_tx.send((stage, release_tx)).unwrap();
                let _ = release_rx.await;
            })
        }));
    h.save_manifest(&h.manifest(&connection, 101));
    h.send_block(&connection, 101, true).await;
    for expected in ["issue_embedded_scope", "begin", "prepare", "apply"] {
        let (stage, release) = tokio::time::timeout(Duration::from_secs(2), gate_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stage, expected);
        let response = super::baseline(
            super::State(parser.clone()),
            super::HeaderMap::new(),
            super::Path(key.into()),
        )
        .await
        .unwrap_err();
        assert_eq!(response.0, super::StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.1.0["publication"]["publishedRef"], serde_json::to_value(&old).unwrap());
        release.send(()).unwrap();
    }
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    let super::Json(snapshot) = super::baseline(
        super::State(parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 101);
    parser.close().await;
}

#[tokio::test]
async fn baseline_race_retry_returns_live_snapshot_and_preserves_non_live_error() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let live = parser.stream_status(key).unwrap();
    let statuses = parser.stream_statuses.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = calls.clone();
    let session = live.session_id.clone();
    let signal = parser.bank_signals[key].clone();
    parser.stores[key].lock().unwrap().scope_now = Arc::new(move || {
        let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 7 {
            statuses[key].lock().unwrap().session_id = "replacement-session".into();
        } else if call == 8 {
            statuses[key].lock().unwrap().session_id = session.clone();
            signal.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
        xone_observability::now_ms()
    });
    let super::Json(snapshot) = super::baseline(
        super::State(parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 100);
    assert!(calls.load(Ordering::SeqCst) >= 8);
    parser.stream_update(key, |s| *s = live.clone());
    let statuses = parser.stream_statuses.clone();
    let calls = Arc::new(AtomicU64::new(0));
    let observed = calls.clone();
    parser.stores[key].lock().unwrap().scope_now = Arc::new(move || {
        let call = observed.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 7 {
            statuses[key].lock().unwrap().session_id = "replacement-session".into();
        } else if call == 8 {
            statuses[key].lock().unwrap().phase = "STOPPED".into();
        }
        xone_observability::now_ms()
    });
    let error = super::baseline(
        super::State(parser.clone()),
        super::HeaderMap::new(),
        super::Path(key.into()),
    )
    .await
    .unwrap_err();
    assert_eq!(error.1.0["error"], "STREAM_OWNER_EVIDENCE_CHANGED");
    parser.close().await;
}

#[tokio::test]
async fn retained_bank_publication_rechecks_session_after_owner_authority() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _connection = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(101);
    });
    let calls = std::sync::Arc::new(AtomicU64::new(0));
    let signal = parser.bank_signals[key].clone();
    let observed_calls = calls.clone();
    parser.stores[key].lock().unwrap().scope_now = std::sync::Arc::new(move || {
        let call = observed_calls.fetch_add(1, Ordering::SeqCst) + 1;
        if call == 2 {
            signal.send_modify(|epoch| *epoch = epoch.wrapping_add(1));
        }
        xone_observability::now_ms()
    });
    assert!(parser.retained_publication(key).await.is_err());
    assert!(calls.load(Ordering::SeqCst) >= 2);
    parser.close().await;
}

#[tokio::test]
async fn bank_wait_binds_one_publication_and_rechecks_the_owner() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _c = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let actor = parser.chain_actors[key].lock().await;
    let live = parser.stream_status(key).unwrap();
    let signal = &parser.bank_signals[key];
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "100".parse().unwrap());
    let begin = || parser.stream_update(key, |s| {
        *s = live.clone();
        s.phase = "PUBLISHING_BANK".into();
        s.published_bank_slot = Some(99);
        s.pending_scope_session = Some("warming".into());
    });
    fn poll_wait<F: Future>(future: Pin<&mut F>) {
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(future.poll(&mut cx).is_pending());
    }
    begin();
    let mut cancelled = Box::pin(parser.current_after_bank(key, &headers));
    poll_wait(cancelled.as_mut());
    assert_eq!(signal.receiver_count(), 1);
    drop(cancelled);
    assert_eq!(signal.receiver_count(), 0);
    let mut short = super::HeaderMap::new();
    short.insert("x-xone-wait-bank-ms", "1".parse().unwrap());
    assert_eq!(parser.current_after_bank(key, &short).await.err().unwrap().0, "CHAIN_NOT_READY");
    for case in ["publish", "disconnect", "revoked", "generation", "session", "source", "catalog", "later"] {
        begin();
        let mut read = Box::pin(parser.current_after_bank(key, &headers));
        poll_wait(read.as_mut());
        if case == "disconnect" {
            parser.stream_update(key, |s| s.phase = "HEAD_FIRST_REQUIRED".into());
        }
        if case == "revoked" {
            parser.cancel_bank_wait(key);
        }
        parser.stream_update(key, |s| {
            *s = live.clone();
            match case {
                "generation" => s.wal_generation += 1,
                "session" => s.session_id.push('x'),
                "source" => s.source_id.push('x'),
                "catalog" => s.catalog_identity.push('x'),
                "later" => s.published_bank_slot = Some(101),
                _ => {}
            }
        });
        let result = read.await;
        if case == "publish" {
            assert_eq!(result.unwrap().reference.block.number_or_slot, 100);
        } else {
            assert_eq!(result.err().unwrap().0, "CHAIN_NOT_READY", "{case}");
        }
    }
    begin();
    // Stage the changed authority file completely before arming the 100 ms
    // notification wait. Replace the live file only after the wait is armed,
    // so the owner recheck must observe a change made during the wait.
    h.catalog.revision += 1;
    let catalog = h.directory.0.join("catalog.json");
    let staged_catalog = h.directory.0.join("catalog.owner-evidence.pending");
    {
        use std::io::Write;
        let mut file = std::fs::File::create(&staged_catalog).unwrap();
        file.write_all(&serde_json::to_vec(&h.catalog).unwrap())
            .unwrap();
        file.sync_all().unwrap();
    }
    let mut read = Box::pin(parser.current_after_bank(key, &headers));
    poll_wait(read.as_mut());
    std::fs::rename(&staged_catalog, &catalog).unwrap();
    parser.stream_update(key, |s| *s = live.clone());
    assert_eq!(read.await.err().unwrap().0, "STREAM_OWNER_EVIDENCE_CHANGED");
    begin();
    let mut stopped = Box::pin(parser.current_after_bank(key, &headers));
    poll_wait(stopped.as_mut());
    parser.stream_stop.send_replace(true);
    assert_eq!(stopped.await.err().unwrap().0, "CHAIN_NOT_READY");
    drop(actor);
    parser.close().await;
}

#[tokio::test]
async fn bank_wait_live_read_crossing_publication_is_bound_to_one_child() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let key = "solana:localnet";
    let c = first_live_bank(&mut h, &parser, 100).await;
    h.save_manifest(&h.manifest(&c, 101));
    let initial = parser.stream_status(key).unwrap();
    let parent = parser.checked_current(key).await.unwrap();
    let mut previous = crate::store::Store::open(
        &h.directory.0.join("parent"),
        &parent.reference.owner_service,
        parent.reference.owner_assignment_version,
    ).unwrap();
    previous.publish_baseline(parent).unwrap();
    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    let actor = parser.chain_actors[key].lock().await;
    let live = parser.stream_status(key).unwrap();
    let child = parser.checked_current(key).await.unwrap().reference;
    let mut cx = Context::from_waker(std::task::Waker::noop());
    for case in [
        "publish", "slow_check", "expired", "no_header", "no_marker", "generation", "session", "source",
        "catalog", "moved_parent", "skip", "revoked", "second_bank", "final_revocation",
    ] {
        let mut headers = super::HeaderMap::new();
        if case != "no_header" {
            let budget = if case == "expired" { "1" } else { "100" };
            headers.insert("x-xone-wait-bank-ms", budget.parse().unwrap());
        }
        // Both snapshots are already on disk. Only the untrusted parent pin
        // sees the old store; all authority checks run against the real owner.
        let writer = parser.writers[key].lock().await;
        parser.stream_update(key, |s| *s = initial.clone());
        std::mem::swap(&mut *parser.stores[key].lock().unwrap(), &mut previous);
        let mut read = Box::pin(parser.current_after_bank(key, &headers));
        assert!(read.as_mut().poll(&mut cx).is_pending());
        std::mem::swap(&mut *parser.stores[key].lock().unwrap(), &mut previous);
        parser.stream_update(key, |s| {
            s.phase = "PUBLISHING_BANK".into();
            s.complete_bank_slot = Some(101);
            match case {
                "no_marker" => s.phase = "HEAD_FIRST_REQUIRED".into(),
                "generation" => s.wal_generation += 1,
                "session" => s.session_id.push('x'),
                "source" => s.source_id.push('x'),
                "catalog" => s.catalog_identity.push('x'),
                "moved_parent" => s.published_bank_slot = Some(99),
                "skip" => s.complete_bank_slot = Some(102),
                _ => {}
            }
        });
        if case == "expired" {
            tokio::time::sleep(Duration::from_millis(3)).await;
        }
        if case == "revoked" {
            parser.cancel_bank_wait(key);
        }
        drop(writer);
        if matches!(case, "publish" | "slow_check" | "second_bank" | "final_revocation") {
            assert!(read.as_mut().poll(&mut cx).is_pending(), "{case}");
            let guard = parser.writers[key].lock().await;
            parser.stream_update(key, |s| *s = live.clone());
            assert!(read.as_mut().poll(&mut cx).is_pending(), "{case}");
            if case == "slow_check" {
                // The notification has already arrived. Hold the final writer
                // read past the full 100 ms notification budget.
                tokio::time::sleep(Duration::from_millis(110)).await;
            }
            if case == "final_revocation" {
                parser.cancel_bank_wait(key);
            }
            if case == "second_bank" {
                parser.stream_update(key, |s| {
                    s.phase = "PUBLISHING_BANK".into();
                    s.complete_bank_slot = Some(102);
                });
            }
            drop(guard);
        }
        let result = read.await;
        if matches!(case, "publish" | "slow_check") {
            assert_eq!(result.unwrap().reference, child);
        } else {
            assert_eq!(result.err().unwrap().0, "CHAIN_NOT_READY", "{case}");
        }
        assert_eq!(parser.bank_signals[key].receiver_count(), 0);
        parser.stream_update(key, |s| *s = live.clone());
    }
    drop(actor);
    parser.close().await;
}

struct QuoteFixture {
    h: Harness,
    parser: Parser,
    c: Connection,
    calls: tokio::sync::mpsc::Receiver<tokio::sync::oneshot::Sender<u64>>,
    blocks: tokio::sync::mpsc::UnboundedReceiver<u64>,
    fork: std::sync::Arc<std::sync::atomic::AtomicBool>,
    server: tokio::task::JoinHandle<()>,
}

async fn quote_fixture() -> QuoteFixture {
    use axum::{routing::post, Json, Router};
    use serde_json::Value;
    use tokio::sync::{mpsc, oneshot};
    let mut h = Harness::new().await;
    let key = "solana:localnet";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    h.cfg.config.history.enabled = false;
    // All seven durable Banks and confirmed RPC replies use one timestamp.
    // Keep that fixture valid across the full sequence of 4 s publication
    // barriers, independently of the request deadline and 1/100 ms waits.
    h.cfg.config.startup.max_baseline_age_ms = 30_000;
    h.cfg.config.yellowstone.get_mut(key).unwrap().idle_timeout_ms = 4_000;
    h.cfg.config.chains[0].rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let genesis = h.catalog.genesis_hash.clone();
    let time = xone_observability::now_ms() / 1000;
    // The test drives each getSlot separately. No timing assumptions about
    // when the RPC lands relative to the next durable publication.
    let (send, calls) = mpsc::channel::<oneshot::Sender<u64>>(1);
    let (record, blocks) = mpsc::unbounded_channel();
    let fork = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let fork_rpc = fork.clone();
    let handler = Router::new().route("/", post(move |Json(body): Json<Value>| {
        let send = send.clone();
        let genesis = genesis.clone();
        let fork = fork_rpc.clone();
        let record = record.clone();
        async move {
            let result = match body["method"].as_str().unwrap() {
                "getGenesisHash" => json!(genesis),
                "getSlot" => {
                    assert_eq!(body["params"][0]["commitment"], "confirmed");
                    let (reply, rx) = oneshot::channel();
                    send.send(reply).await.unwrap();
                    json!(rx.await.unwrap())
                }
                "getBlock" => {
                    let n = body["params"][0].as_u64().unwrap();
                    record.send(n).unwrap();
                    let hash = if n == 110 && fork.load(Ordering::Acquire) { blockhash(200) } else { blockhash(n) };
                    let parent = if n == 113 { 110 } else { n - 1 };
                    json!({"blockhash":hash, "previousBlockhash":blockhash(parent),
                           "parentSlot":parent, "blockTime":time})
                }
                _ => panic!("unexpected request {body}"),
            };
            Json(json!({"id":1,"jsonrpc":"2.0","result":result}))
        }
    }));
    let server = tokio::spawn(async move { axum::serve(listener, handler).await.unwrap() });
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = first_live_bank_at(&mut h, &parser, 100, Some(time * 1000)).await;
    for slot in 101..=106 {
        let mut manifest = h.manifest(&c, slot);
        manifest.timestamp_ms = time * 1000;
        h.save_manifest(&manifest);
    }
    QuoteFixture { h, parser, c, calls, blocks, fork, server }
}

#[tokio::test]
async fn quote_head_rebinds_to_a_hash_linked_confirmed_head_across_empty_slots() {
    let QuoteFixture { h, parser, c, mut calls, blocks: _blocks, server, .. } = quote_fixture().await;
    let key = "solana:localnet";
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "100".parse().unwrap());
    let mut request = Box::pin(super::quote_head(
        super::State(parser.clone()), headers, super::Path(key.into()),
    ));
    // The first RPC is a barrier. Finish publishing before returning the
    // response so no storage work is subject to the notification budget.
    let first = tokio::select! {
        result = &mut request => panic!("expected first RPC: {result:?}"),
        call = calls.recv() => call.unwrap(),
    };
    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    first.send(110).unwrap();
    let second = tokio::select! {
        result = &mut request => panic!("expected rebind: {result:?}"),
        call = calls.recv() => call.unwrap(),
    };
    second.send(113).unwrap();
    let super::Json(body) = request.await.unwrap();
    assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], 101);
    assert_eq!(body["observedHead"]["number_or_slot"], 113);
    assert_eq!(body["observedHead"]["parent_hash"], blockhash(110));
    parser.close().await;
    server.abort();
}

#[tokio::test]
async fn quote_head_wait_timeout_reuses_retained_bank_and_real_head() {
    let QuoteFixture { h, parser, c, mut calls, mut blocks, server, .. } = quote_fixture().await;
    let key = "solana:localnet";
    let old = parser.checked_current(key).await.unwrap().reference;
    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(old.block.number_or_slot + 1);
    });
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "1".parse().unwrap());
    let request = tokio::spawn(super::quote_head(
        super::State(parser.clone()), headers, super::Path(key.into()),
    ));
    let call = tokio::time::timeout(Duration::from_secs(30), calls.recv())
        .await
        .unwrap()
        .unwrap();
    call.send(110).unwrap();
    let response = request.await.unwrap().unwrap();
    let super::Json(body) = response;
    assert_eq!(body["snapshotRef"], serde_json::to_value(&old).unwrap());
    assert_eq!(body["observedHead"]["number_or_slot"], 110);

    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(old.block.number_or_slot + 1);
    });
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "1".parse().unwrap());
    let request = tokio::spawn(super::quote_head(
        super::State(parser.clone()), headers, super::Path(key.into()),
    ));
    parser.cancel_bank_wait(key);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(30), request)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .1
            .0["error"],
        "CHAIN_NOT_READY"
    );
    assert!(calls.try_recv().is_err(), "revocation must avoid RPC");

    h.send_block(&c, 101, true).await;
    wait(&parser, |status| status.phase == "LIVE" && status.published_bank_slot == Some(101)).await;
    parser.stream_update(key, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.complete_bank_slot = Some(102);
    });
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "1".parse().unwrap());
    let request = tokio::spawn(super::quote_head(
        super::State(parser.clone()), headers, super::Path(key.into()),
    ));
    let call = tokio::time::timeout(Duration::from_secs(30), calls.recv())
        .await
        .unwrap()
        .unwrap();
    h.send_block(&c, 102, true).await;
    wait(&parser, |status| status.phase == "LIVE" && status.published_bank_slot == Some(102)).await;
    call.send(110).unwrap();
    tokio::time::timeout(Duration::from_secs(30), calls.recv())
        .await
        .unwrap()
        .unwrap()
        .send(110)
        .unwrap();
    let super::Json(body) = request.await.unwrap().unwrap();
    assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], 102);
    assert_eq!(body["observedHead"]["number_or_slot"], 110);
    while blocks.try_recv().is_ok() {}
    drop(c);
    drop(h);
    parser.close().await;
    server.abort();
}

#[tokio::test]
async fn quote_head_handoff_rebuilds_the_path_and_binds_its_first_publication() {
    let QuoteFixture { h, parser, c, mut calls, mut blocks, server, .. } = quote_fixture().await;
    let key = "solana:localnet";
    let chain = &h.cfg.config.chains[0];
    let previous = parser.current(key).unwrap().reference;
    let mut bank = previous.block.clone();
    bank.number_or_slot = 101;
    bank.parent_hash = previous.block.hash.clone();
    bank.hash = blockhash(101);
    let start = || parser.prefetch_handoff_head(chain, &previous, "next", &bank);
    assert!(start().is_none(), "no speculative traffic before HEAD use");
    let mut headers = super::HeaderMap::new();
    headers.insert("x-xone-wait-bank-ms", "100".parse().unwrap());
    let request = tokio::spawn(super::quote_head(
        super::State(parser.clone()), headers, super::Path(key.into()),
    ));
    let limit = Duration::from_secs(30);
    tokio::time::timeout(limit, calls.recv()).await.unwrap().unwrap().send(110).unwrap();
    let _ = request.await.unwrap().unwrap();
    while blocks.try_recv().is_ok() {}

    let pending = start().unwrap();
    let reply = tokio::time::timeout(limit, calls.recv()).await.unwrap().unwrap();
    // Hold the speculative RPC across publication. The two owner snapshots
    // are real commits. Model promotion by changing only the session label.
    h.send_block(&c, 101, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(101)).await;
    let first = parser.current(key).unwrap().reference;
    let mut live = parser.stream_status(key).unwrap();
    let original = live.clone();
    live.session_id = "next".into();
    parser.publish_handoff_head(key, pending, &live, first.clone());
    let assert_no_relay = || {
        parser.stream_update(key, |s| *s = live.clone());
        assert!(parser.prefetch_handoff_head(chain, &first, "another", &bank).is_none());
        parser.stream_update(key, |s| *s = original.clone());
    };
    let lookup = |status: &super::StreamStatus, snapshot: &super::SnapshotRef| {
        let epoch = *parser.bank_signals[key].borrow();
        parser.head_paths.lock().unwrap().get_mut(key).unwrap().verified_for(status, epoch, snapshot)
    };
    assert!(lookup(&live, &first).is_none());
    assert_no_relay();
    reply.send(110).unwrap();
    tokio::time::timeout(limit, async {
        while lookup(&live, &first).is_none() {
            tokio::task::yield_now().await;
        }
    }).await.unwrap();
    assert_no_relay();
    for expected in (101..=110).rev() {
        assert_eq!(blocks.try_recv().unwrap(), expected, "must rebuild the whole path");
    }
    h.send_block(&c, 102, true).await;
    wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(102)).await;
    let current = parser.current(key).unwrap().reference;
    let mut successor = parser.stream_status(key).unwrap();
    assert!(lookup(&successor, &current).is_none());
    successor.session_id = live.session_id;
    let prior = lookup(&successor, &current).unwrap();
    let deadline = tokio::time::Instant::now() + limit;
    let (result, ()) = tokio::join!(
        parser.rpc.quote_head_path(chain, &current.block, 30_000, deadline, Some(&prior)),
        async { tokio::time::timeout(limit, calls.recv()).await.unwrap().unwrap().send(110).unwrap() }
    );
    assert_eq!(result.unwrap().0.number_or_slot, 110);
    for expected in [110, 109, 103, 102] {
        assert_eq!(blocks.try_recv().unwrap(), expected);
    }
    assert!(blocks.try_recv().is_err());
    parser.cancel_bank_wait(key);
    assert!(lookup(&successor, &current).is_none());
    parser.close().await;
    server.abort();
}

#[tokio::test]
async fn quote_head_crossing_bank_publication_rebinds_once_and_rejects_regression() {
    use axum::Json;
    let QuoteFixture { h, parser, c, mut calls, mut blocks, fork, server } = quote_fixture().await;
    let key = "solana:localnet";
    for (case, slot, budget) in [
        ("timeout", 101, "1"), ("advance", 101, "100"), ("regress", 102, "100"),
        ("revoked", 103, "100"), ("fork", 104, "100"),
    ] {
        let mut headers = super::HeaderMap::new();
        headers.insert("x-xone-wait-bank-ms", budget.parse().unwrap());
        let request = tokio::spawn(super::quote_head(
            super::State(parser.clone()), headers, super::Path(key.into()),
        ));
        let first = tokio::time::timeout(Duration::from_secs(30), calls.recv()).await.unwrap().unwrap();
        if case != "timeout" {
            h.send_block(&c, slot, true).await;
            wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(slot)).await;
        }
        let actor = parser.chain_actors[key].lock().await;
        let live = parser.stream_status(key).unwrap();
        parser.stream_update(key, |s| {
            s.phase = "ASSEMBLING_UNCERTAIN".into();
            s.published_bank_slot = Some(slot - 1);
            s.complete_bank_slot = Some(slot);
        });
        first.send(110).unwrap();
        if case == "timeout" {
            let Json(body) = request.await.unwrap().unwrap();
            assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], 100);
            assert_eq!(body["observedHead"]["number_or_slot"], 110);
            parser.stream_update(key, |s| *s = live);
            continue;
        }
        tokio::time::timeout(Duration::from_secs(30), async {
            while parser.bank_signals[key].receiver_count() == 0 {
                tokio::task::yield_now().await;
            }
        }).await.unwrap();
        parser.stream_update(key, |s| *s = live);
        let second = tokio::time::timeout(Duration::from_secs(30), calls.recv()).await.unwrap().unwrap();
        if case == "revoked" {
            parser.cancel_bank_wait(key);
        }
        fork.store(case == "fork", Ordering::Release);
        second.send(match case {
            "advance" => 111,
            "regress" => 109,
            _ => 110,
        }).unwrap();
        let result = request.await.unwrap();
        if case == "advance" {
            let Json(body) = result.unwrap();
            assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], slot);
            assert_eq!(body["observedHead"]["number_or_slot"], 111);
        } else {
            assert_eq!(result.unwrap_err().1.0["error"], "QUOTE_HEAD_UNAVAILABLE");
        }
        drop(actor);
    }
    // Pin the first owner read behind the writer mutex. Local publication
    // commits via RocksDB, independently of this PostgreSQL lease reader.
    // Hold the *notification* at the publication barrier, not the write,
    // so the 100 ms budget does not depend on the speed of the test disk.
    fork.store(false, Ordering::Release);
    for (case, slot) in [
        ("timeout", 105), ("revoke", 105), ("wrong_generation", 105),
        ("skip", 105), ("advance", 105), ("second_bank", 106),
    ] {
        let mut headers = super::HeaderMap::new();
        let budget = if case == "timeout" { "1" } else { "100" };
        headers.insert("x-xone-wait-bank-ms", budget.parse().unwrap());
        let writer = parser.writers[key].lock().await;
        let mut request = Box::pin(super::quote_head(
            super::State(parser.clone()), headers, super::Path(key.into()),
        ));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        let publish = matches!(case, "advance" | "second_bank");
        if publish {
            h.send_block(&c, slot, true).await;
            wait(&parser, |s| s.phase == "LIVE" && s.published_bank_slot == Some(slot)).await;
        }
        let actor = parser.chain_actors[key].lock().await;
        let live = parser.stream_status(key).unwrap();
        parser.stream_update(key, |s| {
            s.phase = "PUBLISHING_BANK".into();
            s.published_bank_slot = Some(slot - 1);
            s.complete_bank_slot = Some(slot + u64::from(case == "skip"));
            if case == "wrong_generation" {
                s.wal_generation += 1;
            }
        });
        drop(writer);
        if case != "wrong_generation" {
            assert!(request.as_mut().poll(&mut cx).is_pending());
            assert_eq!(parser.bank_signals[key].receiver_count(), 1, "{case}");
        }
        if case == "skip" {
            // A skipped slot can start a wait, but the notification must
            // still publish that exact slot.
            parser.stream_update(key, |s| *s = live.clone());
        }
        if case == "revoke" {
            parser.cancel_bank_wait(key);
        }
        if publish {
            parser.stream_update(key, |s| *s = live.clone());
            let first = tokio::select! {
                result = &mut request => panic!("rejected before the first RPC: {result:?}"),
                call = calls.recv() => call.unwrap(),
            };
            if case == "second_bank" {
                parser.stream_update(key, |s| {
                    s.phase = "PUBLISHING_BANK".into();
                    s.complete_bank_slot = Some(slot + 1);
                });
            }
            first.send(110).unwrap();
        } else if case == "timeout" {
            let call = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    result = &mut request => panic!("request completed before RPC: {result:?}"),
                    call = calls.recv() => call.unwrap(),
                }
            })
            .await
            .unwrap();
            call.send(110).unwrap();
        }
        let result = request.await;
        if case == "timeout" {
            let Json(body) = result.unwrap();
            assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], slot - 1);
            assert_eq!(body["observedHead"]["number_or_slot"], 110);
        } else if case == "advance" {
            let Json(body) = result.unwrap();
            assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], slot);
            assert_eq!(body["observedHead"]["number_or_slot"], 110);
        } else {
            assert_eq!(result.unwrap_err().1.0["error"], "CHAIN_NOT_READY", "{case}");
        }
        assert!(calls.try_recv().is_err());
        assert_eq!(parser.bank_signals[key].receiver_count(), 0);
        parser.stream_update(key, |s| *s = live);
        drop(actor);
    }
    // The last successful request verified 110 down to Bank 105. Hold
    // the next notification after Bank 106 has reached the durable store.
    // A request entering during publication must still reuse the verified
    // interior, but neither boundary may come from that path.
    let actor = parser.chain_actors[key].lock().await;
    let live = parser.stream_status(key).unwrap();
    assert_eq!(live.published_bank_slot, Some(106));
    while blocks.try_recv().is_ok() {}
    for case in ["publish", "second_bank", "session", "revoke"] {
        parser.stream_update(key, |s| {
            s.phase = "CHECKPOINTING_BANK".into();
            s.published_bank_slot = Some(105);
            s.complete_bank_slot = Some(106);
        });
        let mut headers = super::HeaderMap::new();
        headers.insert("x-xone-wait-bank-ms", "100".parse().unwrap());
        let mut request = Box::pin(super::quote_head(
            super::State(parser.clone()), headers, super::Path(key.into()),
        ));
        let mut cx = Context::from_waker(std::task::Waker::noop());
        assert!(request.as_mut().poll(&mut cx).is_pending());
        assert_eq!(parser.bank_signals[key].receiver_count(), 1);
        if case == "revoke" {
            parser.cancel_bank_wait(key);
        }
        parser.stream_update(key, |s| {
            *s = live.clone();
            if case == "session" {
                s.session_id.push('x');
            }
        });
        if matches!(case, "publish" | "second_bank") {
            let first = tokio::select! {
                result = &mut request => panic!("rejected before HEAD: {result:?}"),
                call = calls.recv() => call.unwrap(),
            };
            if case == "second_bank" {
                parser.stream_update(key, |s| {
                    s.phase = "PUBLISHING_BANK".into();
                    s.complete_bank_slot = Some(107);
                });
            }
            first.send(110).unwrap();
        }
        let result = request.await;
        if case == "publish" {
            let Json(body) = result.unwrap();
            assert_eq!(body["snapshotRef"]["block"]["number_or_slot"], 106);
            assert_eq!(body["observedHead"]["number_or_slot"], 110);
            for expected in [110, 109, 107, 106] {
                assert_eq!(blocks.try_recv().unwrap(), expected);
            }
            assert!(blocks.try_recv().is_err());
        } else {
            assert_eq!(result.unwrap_err().1.0["error"], "CHAIN_NOT_READY", "{case}");
        }
        assert!(calls.try_recv().is_err());
        assert_eq!(parser.bank_signals[key].receiver_count(), 0);
        parser.stream_update(key, |s| *s = live.clone());
    }
    drop(actor);
    parser.close().await;
    server.abort();
}

async fn read_race(change_phase: bool) {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let c = first_live_bank(&mut h, &parser, 100).await;
    let count = std::sync::Arc::new(AtomicU64::new(0));
    let calls = count.clone();
    let statuses = parser.stream_statuses.clone();
    // Instrument only the test clock at the last authority read, representing a
    // concurrent finalized-incomplete ingress transition while authority I/O settles.
    parser.stores["solana:localnet"].lock().unwrap().scope_now = std::sync::Arc::new(move || {
        if calls.fetch_add(1, Ordering::SeqCst) + 1 == 7 {
            let mut status = statuses["solana:localnet"].lock().unwrap();
            if change_phase {
                status.phase = "ASSEMBLING_UNCERTAIN".into();
            } else {
                status.session_id = "replacement-session".into();
            }
        }
        xone_observability::now_ms()
    });
    let result = parser.checked_current("solana:localnet").await;
    println!(
        "REPRO checked_current success={} phase={} authority-clock-calls={}",
        result.is_ok(),
        parser.stream_status("solana:localnet").unwrap().phase,
        count.load(Ordering::SeqCst)
    );
    if change_phase {
        assert_eq!(
            parser.stream_status("solana:localnet").unwrap().phase,
            "ASSEMBLING_UNCERTAIN"
        );
        assert!(parser.current("solana:localnet").is_err());
    } else {
        assert_eq!(
            parser.stream_status("solana:localnet").unwrap().session_id,
            "replacement-session"
        );
    }
    assert!(
        result.is_err(),
        "final authority I/O must not return an invalidated scope"
    );
    parser.close().await;
    drop(parser);
    drop(c);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_authority_io_rechecks_ingress_visibility() {
    read_race(true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn last_authority_io_rechecks_receipt_session() {
    read_race(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn verified_scope_rejects_incomplete_receipts_and_missing_accounts() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _c = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    let mut material = parser.certified.lock().unwrap()[key].clone();
    let chain = &h.cfg.config.chains[0];
    let (snapshot, _) = parser.verified_scope(chain, material.clone()).unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 100);
    let mut invalid = material.clone();
    invalid.receipt.cursor.sequence = 0;
    assert!(parser.verified_scope(chain, invalid).is_err());
    let mut subset = Parser::bank_subset(&material, chain).unwrap();
    subset.accounts.clear();
    material.bank = std::sync::Arc::new(subset);
    assert!(parser.verified_scope(chain, material).is_err());
    parser.close().await;
}

#[test]
fn owner_checkpoint_requires_exact_unreversed_frame() {
    let dir = Temp::new();
    let chain = "solana:localnet";
    let limits = FrameWalLimits {
        max_frame_bytes: 4096,
        max_total_bytes: 16_384,
        max_records: 8,
    };
    let mut wal = FrameWal::open(&dir.0, chain, limits).unwrap();
    let mut capture = |sequence| {
        wal.capture(RawFrame {
            source: SourceSession { source_id: "source".into(), session_id: "session".into() },
            sequence,
            receive_timestamp_ms: sequence,
            protobuf: vec![1, 2, 3],
        }).unwrap()
    };
    let first = capture(1);
    let second = capture(2);
    let mut proof = crate::owner_scope::CommittedWal {
        chain: chain.into(),
        source_id: "source".into(),
        session_id: "session".into(),
        wal_generation: wal.generation(),
        cursor: WalCursor::start(),
        bank: BankId { slot: 100, bank_id: 100 },
        blockhash: "bank".into(),
        commit_id: "owner".into(),
        finalized_witness: None,
    };
    assert!(wal.commit_checkpoint(&proof).is_err());
    proof.cursor = second.clone();
    proof.cursor.record_sha256 = first.record_sha256.clone();
    assert_eq!(wal.commit_checkpoint(&proof).unwrap_err().0, "STREAM_OWNER_WAL_BINDING");
    proof.cursor = second.clone();
    proof.wal_generation += 1;
    assert_eq!(wal.commit_checkpoint(&proof).unwrap_err().0, "STREAM_OWNER_WAL_BINDING");
    assert_eq!(wal.recovery_cursor(), WalCursor::start());
    proof.wal_generation = wal.generation();
    wal.commit_checkpoint(&proof).unwrap();
    proof.cursor = first;
    assert_eq!(wal.commit_checkpoint(&proof).unwrap_err().0, "STREAM_WAL_CURSOR_REGRESSION");
    drop(wal);
    let reopened = FrameWal::open(&dir.0, chain, limits).unwrap();
    assert_eq!(reopened.recovery_cursor(), second);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn scope_metrics_recheck_live_receipt_and_catalog_at_same_slot() {
    let mut h = Harness::new().await;
    let parser = Parser::new(h.cfg.clone()).unwrap();
    parser.start().await.unwrap();
    let _c = first_live_bank(&mut h, &parser, 100).await;
    let key = "solana:localnet";
    // Wait for the publication hook after the live gate opens.
    let actor = parser.chain_actors[key].lock().await;
    let inspect = |visible: bool| {
        let mut metrics = String::new();
        parser.append_scope_metrics(&mut metrics);
        assert!(metrics.contains("xone_startup_to_live_subscription_seconds"));
        assert!(metrics.contains("xone_first_qualified_snapshot_seconds"));
        assert_eq!(metrics.contains("xone_online_generation"), visible);
        assert_eq!(metrics.contains("xone_online_state_age_seconds"), visible);
        assert_eq!(metrics.contains("xone_baseline_source_info{chain=\"solana:localnet\",source=\"CURRENT_CHAIN_STATE\"} 1\n"), visible);
        assert_eq!(metrics.contains("xone_baseline_age_seconds"), visible);
        assert_eq!(metrics.contains("xone_bounded_tail_bytes{chain=\"solana:localnet\"} 0\n"), visible);
        assert_eq!(
            metrics.contains("xone_active_scope_pool_count{chain=\"solana:localnet\"} 0\n"),
            !visible
        );
    };
    inspect(true);
    let old = parser.stream_status(key).unwrap();
    for mismatch in 0..5 {
        let mut changed = old.clone();
        match mismatch {
            0 => changed.session_id.push('x'),
            1 => changed.source_id.push('x'),
            2 => changed.wal_generation += 1,
            3 => changed.committed_cursor += 1,
            _ => changed.catalog_identity.push('x'),
        }
        *parser.stream_statuses[key].lock().unwrap() = changed;
        inspect(false);
    }
    *parser.stream_statuses[key].lock().unwrap() = old;
    inspect(true);
    h.catalog.revision += 1;
    write_json(&h.directory.0.join("catalog.json"), &h.catalog);
    inspect(false);
    drop(actor);
    parser.close().await;
}
