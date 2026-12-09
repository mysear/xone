//! Frozen Bank inputs and separately served finalized observations for the local failover test.
use super::{blockhash, write_json, ApiServer, Connection, Harness};
use axum::body::Bytes;
use base64::{engine::general_purpose::STANDARD, Engine};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use xone_bank_source::{
    ordered_receipt_details_digest, ordered_receipt_digest, ordered_transaction_digest,
    NativeTransactionWitness,
};
use xone_solana_ingest::{bank_manifest::BankManifest, verify_archived_bank_pair, ArchivedBankPin};

const CHAIN: &str = "solana:localnet";
pub(super) const FIRST_SLOT: u64 = 100;
pub(super) const LAST_SLOT: u64 = 105;

pub(super) fn manifest(
    harness: &Harness,
    connection: &Connection,
    source: &str,
    slot: u64,
    block_time: u64,
) -> BankManifest {
    let mut manifest = harness.manifest(connection, slot);
    manifest.timestamp_ms = block_time * 1_000;
    manifest.version = 5;
    manifest.source_id = source.into();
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
    let bank_id = manifest.bank.bank_id;
    let hash = &manifest.bank.blockhash;
    manifest.native_transactions = Some(NativeTransactionWitness {
        transaction_count: 0,
        ordered_signatures_sha256: ordered_transaction_digest(slot, bank_id, hash, 0, []),
        ordered_receipts_sha256: Some(ordered_receipt_digest(slot, bank_id, hash, 0, [])),
        ordered_receipt_details_sha256: Some(ordered_receipt_details_digest(
            slot,
            bank_id,
            hash,
            0,
            [],
        )),
    });
    manifest
}

pub(super) struct Witness {
    endpoint: String,
    observations: Arc<Mutex<Vec<Value>>>,
    server: ApiServer,
}

impl Witness {
    pub(super) async fn start(genesis: String, block_time: u64) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let observations = Arc::new(Mutex::new(Vec::new()));
        let trace = observations.clone();
        let handler = axum::Router::new().route(
            "/",
            axum::routing::post(move |body: Bytes| {
                let genesis = genesis.clone();
                let trace = trace.clone();
                async move {
                    let request: Value = serde_json::from_slice(&body).unwrap();
                    assert_eq!(request["jsonrpc"], "2.0");
                    let result = match request["method"].as_str().unwrap() {
                        "getGenesisHash" => json!(genesis),
                        "getSlot" => {
                            assert_eq!(request["params"], json!([{"commitment":"finalized"}]));
                            json!(LAST_SLOT)
                        }
                        "getBlock" => {
                            let slot = request["params"][0].as_u64().unwrap();
                            assert!((FIRST_SLOT..=LAST_SLOT).contains(&slot));
                            let params = &request["params"][1];
                            assert_eq!(params["commitment"], "finalized");
                            let mut block = json!({"blockhash":blockhash(slot), "previousBlockhash":blockhash(slot-1),
                                "parentSlot":slot-1, "blockTime":block_time});
                            match params["transactionDetails"].as_str().unwrap() {
                                "none" => (),
                                "full" => block["transactions"] = json!([]),
                                other => panic!("unexpected fixture witness transaction detail {other}"),
                            }
                            block
                        }
                        other => panic!("unexpected fixture witness method {other}"),
                    };
                    let response = serde_json::to_vec(&json!({
                        "jsonrpc":"2.0", "id":request["id"], "result":result
                    })).unwrap();
                    trace.lock().unwrap().push(json!({
                        "request_base64":STANDARD.encode(&body), "response_base64":STANDARD.encode(&response),
                        "http_status":200,
                    }));
                    ([(axum::http::header::CONTENT_TYPE, "application/json")], response)
                }
            }),
        );
        let (stop, done) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            axum::serve(listener, handler)
                .with_graceful_shutdown(async {
                    let _ = done.await;
                })
                .await
                .unwrap();
        });
        Self {
            endpoint,
            observations,
            server: ApiServer { stop, task },
        }
    }

    pub(super) fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub(super) async fn export(self, output: &Path) {
        let client = reqwest::Client::new();
        let mut requests =
            vec![json!({"jsonrpc":"2.0", "id":1, "method":"getGenesisHash", "params":[]})];
        requests.extend((FIRST_SLOT..FIRST_SLOT + 4).map(|slot| {
            json!({
                "jsonrpc":"2.0", "id":1, "method":"getBlock", "params":[slot, {
                    "encoding":"json", "transactionDetails":"full", "rewards":false,
                    "commitment":"finalized", "maxSupportedTransactionVersion":1
                }]
            })
        }));
        for request in requests {
            let response: Value = client
                .post(&self.endpoint)
                .json(&request)
                .send()
                .await
                .unwrap()
                .error_for_status()
                .unwrap()
                .json()
                .await
                .unwrap();
            assert_eq!(response["id"], request["id"]);
            assert!(response.get("result").is_some());
        }
        self.server.close().await;
        write_json(
            output,
            &json!({"endpoint":self.endpoint, "observations":*self.observations.lock().unwrap()}),
        );
    }
}

pub(super) fn export_sources(harness: &Harness, output: &Path) {
    let cfg = &harness.cfg.config.yellowstone[CHAIN];
    let mut public = serde_json::to_value(cfg).unwrap();
    let fields = public.as_object_mut().unwrap();
    for private in [
        "manifest_directory",
        "catalog_file",
        "token_file",
        "finalized_witness_rpc_urls",
    ] {
        fields.remove(private);
    }
    fields.insert("failover_sources".into(), Value::Array(cfg.failover_sources.iter().map(|source| {
        json!({"source_id":source.source_id, "endpoint":source.endpoint, "allow_loopback_plaintext":source.allow_loopback_plaintext})
    }).collect()));
    write_json(&output.join("fixture-sources.json"), &public);
    fs::copy(
        harness.directory.0.join("catalog.json"),
        output.join("catalog.json"),
    )
    .unwrap();
}

fn copy_archive(source: &Path, destination: &Path) {
    fs::create_dir(destination).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let target = destination.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_archive(&entry.path(), &target);
        } else {
            assert!(kind.is_file());
            fs::copy(entry.path(), target).unwrap();
        }
    }
}

struct ArchivedFixtureBank {
    segment: PathBuf,
    checksum: String,
    slot: u64,
    hash: String,
}

impl ArchivedFixtureBank {
    fn pin(&self) -> ArchivedBankPin<'_> {
        ArchivedBankPin {
            segment: &self.segment,
            checksum: &self.checksum,
            slot: self.slot,
            blockhash: &self.hash,
        }
    }

    fn route(&self) -> String {
        format!(
            "{}/{}/{}/{}",
            self.segment.file_name().unwrap().to_str().unwrap(),
            self.checksum,
            self.slot,
            self.hash
        )
    }
}

pub(super) async fn export_archives(harness: &Harness, owner: &str, output: &Path) {
    let sealed = output.join("sealed-wal");
    fs::create_dir(&sealed).unwrap();
    let mut banks = BTreeMap::new();
    for entry in fs::read_dir(
        harness
            .directory
            .0
            .join("state/yellowstone/solana-localnet.archives"),
    )
    .unwrap()
    {
        let entry = entry.unwrap();
        let receipt_path = entry.path().join("OWNER_SEGMENT.json");
        if !receipt_path.is_file() {
            continue;
        }
        let receipt: Value = serde_json::from_slice(&fs::read(receipt_path).unwrap()).unwrap();
        let checksum = receipt["checksum"].as_str().unwrap();
        let refs = receipt["native_refs"].as_array().unwrap();
        let destination = sealed.join(entry.file_name());
        copy_archive(&entry.path(), &destination);
        for slot in FIRST_SLOT..FIRST_SLOT + 4 {
            let hash = blockhash(slot);
            if refs.iter().any(|reference| reference["blockhash"] == hash) {
                assert!(banks
                    .insert(
                        slot,
                        ArchivedFixtureBank {
                            segment: destination.clone(),
                            checksum: checksum.into(),
                            slot,
                            hash,
                        }
                    )
                    .is_none());
            }
        }
    }
    assert_eq!(banks.len(), 4);
    let client = reqwest::Client::new();
    for (name, first, second) in [
        ("primary", 100, 101),
        ("backup", 102, 103),
        ("cross-source", 101, 102),
    ] {
        let (first, second) = (&banks[&first], &banks[&second]);
        let route = if first.segment == second.segment {
            format!("{}/{}/{}", first.route(), second.slot, second.hash)
        } else {
            format!("{}/{}", first.route(), second.route())
        };
        let response = client
            .get(format!(
                "{owner}/internal/chains/{CHAIN}/history-native-bank-pair/{route}"
            ))
            .bearer_auth(&harness.cfg.token)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .bytes()
            .await
            .unwrap();
        let replay =
            verify_archived_bank_pair(&harness.cfg, CHAIN, &[first.pin(), second.pin()]).unwrap();
        assert_eq!(response.as_ref(), replay.as_slice());
        let [parent, child]: [Value; 2] = serde_json::from_slice(&replay).unwrap();
        for report in [&parent, &child] {
            let selected = &report["bank_evidence"]["selected"];
            let rebuilt = report["banks"]
                .as_array()
                .unwrap()
                .iter()
                .find(|bank| {
                    bank["bank"] == selected["bank"]
                        && bank["manifest_sha256"] == selected["manifest_sha256"]
                })
                .unwrap();
            assert_eq!(rebuilt["manifest_version"], 5);
        }
        let bank = &parent["bank_account_boundary"]["bank_state"];
        assert!(bank.is_object());
        assert_eq!(bank, &child["bank_account_boundary"]["parent_state"]);
        fs::write(output.join(format!("{name}-archived-pair.json")), response).unwrap();
    }
}
