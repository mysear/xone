use super::tests::{boot, fixture};
use super::*;
use serde_json::{json, Value};
use std::sync::Arc;
use xone_kafka_transport::{Cursor, KafkaProducer, Unit};
fn catalog(boot: &Bootstrap, head: xone_domain::SnapshotRef, cursor: Cursor) -> RecoveryCatalog {
    let payload = xone_kafka_transport::encode_bootstrap(boot).unwrap();
    use sha2::{Digest, Sha256};
    let m = checkpoint::Manifest {
        schema_version: 2,
        codec: checkpoint::CODEC.into(),
        reference: boot.snapshot.reference.clone(),
        cursor: checkpoint::ManifestCursor {
            topic: boot.cursor.topic.clone(),
            partition: 0,
            next_offset: boot.cursor.offset.to_string(),
        },
        payload: "bootstrap.pb".into(),
        shard_sha256: String::new(),
        sha256: hex::encode(Sha256::digest(&payload)),
        size: payload.len() as u64,
    };
    let raw = serde_json::to_vec(&m).unwrap();
    RecoveryCatalog {
        schema_version: 1,
        checkpoint: Catalog {
            manifest_url: String::new(),
            manifest_sha256: hex::encode(Sha256::digest(&raw)),
            manifest: m,
        },
        head_reference: head,
        head_cursor: checkpoint::ManifestCursor {
            topic: cursor.topic,
            partition: 0,
            next_offset: cursor.offset.to_string(),
        },
    }
}
#[test]
fn recovery_catalog_target_preserves_wide_cursor_and_rejects_era_and_head_confusion() {
    let boot = boot();
    let mut head = boot.snapshot.reference.clone();
    head.journal_seq += 1;
    head.block.number_or_slot += 1;
    head.block.parent_hash = head.block.hash.clone();
    head.block.hash = format!("0x{}", "3".repeat(64));
    let mut cursor = boot.cursor.clone();
    cursor.offset += 4;
    let c = catalog(&boot, head, cursor.clone());
    assert_eq!(recovery_target(&c, 8 << 20, 100).unwrap(), cursor);
    for mode in [
        "writer",
        "canonical",
        "generation",
        "scope",
        "adapter",
        "owner",
        "assignment",
        "topic",
        "offset",
        "over-budget",
        "seq",
        "same-height",
        "pin",
        "hash",
    ] {
        let mut c = c.clone();
        let mut limit = 100;
        match mode {
            "writer" => c.head_reference.writer_epoch += 1,
            "canonical" => c.head_reference.canonical_epoch += 1,
            "generation" => c.head_reference.online_generation += 1,
            "scope" => c.head_reference.scope_hash = "a".repeat(64),
            "adapter" => c.head_reference.adapter_set_hash = "a".repeat(64),
            "owner" => c.head_reference.owner_service = "chain-parser-rust".into(),
            "assignment" => c.head_reference.owner_assignment_version += 1,
            "topic" => c.head_cursor.topic = "wrong.topic".into(),
            "offset" => c.head_cursor.next_offset = boot.cursor.offset.to_string(),
            "over-budget" => limit = 3,
            "seq" => c.head_reference.journal_seq = boot.snapshot.reference.journal_seq,
            "same-height" => {
                c.head_reference.block.number_or_slot = boot.snapshot.reference.block.number_or_slot
            }
            "pin" => c.checkpoint.manifest_sha256 = "a".repeat(64),
            _ => c.head_reference.block.hash = "not-a-hash".into(),
        }
        assert!(recovery_target(&c, 8 << 20, limit).is_err(), "{mode}");
    }
}

#[test]
fn archive_receipt_requires_the_same_topic_and_authority_after_activation() {
    let base = boot();
    let mut activated = base.snapshot.reference.clone();
    activated.journal_seq += 1;
    activated.block.number_or_slot += 1;
    let mut cursor = base.cursor.clone();
    cursor.offset += 4;
    let receipt = ArchiveRecoveryReceipt {
        manifest_sha256: "a".repeat(64),
        payload_sha256: "b".repeat(64),
        checkpoint_reference: base.snapshot.reference,
        checkpoint_cursor: base.cursor,
        activated_reference: activated.clone(),
        activated_cursor: cursor.clone(),
        topic_id: "verified-topic".into(),
        recovery_unix_ns: [1, 2],
        object_reads: None,
    };
    assert!(receipt.applies_to(&activated, &cursor, "verified-topic"));
    let mut replaced = activated.clone();
    replaced.block.hash = format!("0x{}", "c".repeat(64));
    assert!(!receipt.applies_to(&replaced, &cursor, "verified-topic"));
    assert!(!receipt.applies_to(&activated, &cursor, "replacement-topic"));
    let mut next = activated;
    next.journal_seq += 1;
    next.block.number_or_slot += 1;
    assert!(!receipt.applies_to(&next, &cursor, "verified-topic"));
    cursor.offset += 4;
    assert!(receipt.applies_to(&next, &cursor, "verified-topic"));
    next.online_generation += 1;
    assert!(!receipt.applies_to(&next, &cursor, "verified-topic"));
}

#[test]
fn archive_object_metadata_requires_one_complete_versioned_https_response() {
    let url = reqwest::Url::parse("https://archive.example/path/manifest.json").unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-amz-request-id", "01ABCDEF23456789".parse().unwrap());
    headers.insert("x-amz-id-2", "SomeAWSHostId+/=".parse().unwrap());
    assert!(object_read(&url, &headers, 512, 1, 2).is_none());
    headers.insert("x-amz-version-id", "ver+1".parse().unwrap());
    let read = object_read(&url, &headers, 512, 1, 2).unwrap();
    assert_eq!(
        read.host_id_sha256,
        hex::encode(Sha256::digest(b"SomeAWSHostId+/="))
    );
    assert_eq!(
        read.url_sha256,
        hex::encode(Sha256::digest(url.as_str().as_bytes()))
    );
    assert_eq!(read.size, 512);
    assert_eq!(read.read_unix_ns, [1, 2]);
    assert!(read.storage_class.is_none());
    let mut plain = url;
    plain.set_scheme("http").unwrap();
    assert!(object_read(&plain, &headers, 512, 1, 2).is_none());
    plain.set_scheme("https").unwrap();
    headers.append("x-amz-id-2", "SecondAWSHostId+/=".parse().unwrap());
    assert!(object_read(&plain, &headers, 512, 1, 2).is_none());
}

#[tokio::test]
async fn archive_shards_bind_every_versioned_read_in_order() {
    let boot = super::tests::sharded_boot();
    let f = fixture(boot.clone()).await;
    let stored = f.state.lock().unwrap();
    let gateway = "https://archive.example/checkpoints";
    let catalog: Catalog = serde_json::from_slice(&stored.catalog).unwrap();
    let manifest = &catalog.manifest;
    let parts = manifest.parts().unwrap();
    assert!(parts.len() >= 2);
    let start = unix_ns().unwrap() - 1_000_000_000;
    let read = |index: u64, name: &str, size: usize| {
        let url = reqwest::Url::parse(&format!("{gateway}/public-v2/{}/{name}", manifest.sha256))
            .unwrap();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert(
            "x-amz-request-id",
            format!("Request-{index}").parse().unwrap(),
        );
        headers.insert("x-amz-id-2", "SomeAWSHostId+/=".parse().unwrap());
        headers.insert("x-amz-version-id", "ver+1".parse().unwrap());
        let time = start + index * 2_000_000;
        object_read(&url, &headers, size, time, time + 1_000_000)
    };
    let first = read(0, "manifest.json", stored.manifest.len());
    let reads = parts
        .iter()
        .enumerate()
        .map(|(i, part)| read(i as u64 + 1, &part.name, part.size))
        .collect::<Vec<_>>();
    let install = |manifest_sha256, object_reads| {
        ArchiveRecoveryAttempt {
            manifest_sha256,
            payload_sha256: manifest.sha256.clone(),
            checkpoint_reference: boot.snapshot.reference.clone(),
            checkpoint_cursor: boot.cursor.clone(),
            started_unix_ns: start,
            object_reads,
        }
        .installed(
            &boot.snapshot.reference,
            &boot.cursor,
            Some("1234567890abcdef1234567890abcdef"),
        )
        .unwrap()
    };
    let complete = |observations| ArchiveObjectReads::complete(first.clone(), &parts, observations);
    let receipt = install(catalog.manifest_sha256.clone(), complete(reads.clone()));
    assert_eq!(receipt.version(), 3);
    let mut body = serde_json::to_value(&receipt).unwrap();
    let objects = &body["object_reads"];
    assert_eq!(objects.as_object().unwrap().len(), parts.len() + 1);
    assert_eq!(objects["manifest"], json!(first));
    for (index, read) in reads.iter().enumerate() {
        assert_eq!(objects[format!("shard_{index:04}")], json!(read));
    }
    if let Some(path) = std::env::var_os("XONE_ARCHIVE_RECEIPT_OUT") {
        #[derive(serde::Serialize)]
        struct Example<'a> {
            manifest: &'a checkpoint::Manifest,
            receipt: Value,
            gateway_base_url: &'a str,
        }
        body["version"] = receipt.version().into();
        body["scope"] = "ROUTER_ARCHIVE_RECOVERY".into();
        body["chain_key"] = manifest.reference.block.chain_key.clone().into();
        let config = &f.api.config;
        body["config"] = json!({"release":config.release,"public_hash":config.public_hash,"economic_hash":config.economic_hash});
        serde_json::to_writer(
            std::fs::File::create_new(path).unwrap(),
            &Example {
                manifest,
                receipt: body,
                gateway_base_url: gateway,
            },
        )
        .unwrap();
    }

    for mode in [
        "missing", "short", "size", "request", "url", "overlap", "late",
    ] {
        let mut altered = reads.clone();
        let last = altered.last_mut().unwrap().as_mut().unwrap();
        match mode {
            "missing" => altered[0] = None,
            "short" => {
                altered.pop();
            }
            "size" => last.size += 1,
            "request" => last
                .request_id
                .clone_from(&first.as_ref().unwrap().request_id),
            "url" => last
                .url_sha256
                .clone_from(&reads[0].as_ref().unwrap().url_sha256),
            "overlap" => last.read_unix_ns = reads[0].as_ref().unwrap().read_unix_ns,
            "late" => last.read_unix_ns[1] = u64::MAX,
            _ => unreachable!(),
        }
        let fallback = install(catalog.manifest_sha256.clone(), complete(altered));
        assert_eq!(fallback.version(), 1, "{mode}");
        assert!(serde_json::to_value(fallback)
            .unwrap()
            .get("object_reads")
            .is_none());
    }

    // A legacy single object above the shard threshold still has a v2 receipt.
    let mut legacy = manifest.clone();
    legacy.shard_sha256.clear();
    let raw = serde_json::to_vec(&legacy).unwrap();
    let whole = read(1, "bootstrap.pb", stored.payload.len());
    let legacy_reads = ArchiveObjectReads::complete(
        read(0, "manifest.json", raw.len()),
        &legacy.parts().unwrap(),
        vec![whole.clone()],
    );
    let legacy_receipt = install(hex::encode(Sha256::digest(raw)), legacy_reads);
    assert_eq!(legacy_receipt.version(), 2);
    let legacy_body = serde_json::to_value(legacy_receipt).unwrap();
    assert_eq!(legacy_body["object_reads"]["payload"], json!(whole));
    assert_eq!(legacy_body["object_reads"].as_object().unwrap().len(), 2);
}

#[tokio::test]
#[ignore = "requires explicitly owned Kafka and exercises bounded replay before any public activation"]
async fn older_remote_checkpoint_replays_actual_kafka_privately_then_publishes_only_attested_head()
{
    let broker = std::env::var("XONE_TEST_KAFKA_BROKER").expect("owned Kafka required");
    let topic = "test.remote-checkpoint-replay";
    let mut base = super::tests::kafka_boot();
    base.cursor.topic = topic.into();
    let mut producer = KafkaProducer::open(
        std::slice::from_ref(&broker),
        topic,
        "checkpoint-bounded-replay-writer",
        1024,
        8 << 20,
        Duration::from_secs(5),
    )
    .unwrap();
    base.cursor = producer
        .publish(
            &Unit {
                normalized_facts: None,
                kind: "ONLINE_BASELINE_COMMIT".into(),
                snapshot: base.snapshot.clone(),
            },
            || Ok(()),
        )
        .unwrap();
    let mut final_snapshot = base.snapshot.clone();
    let mut target = base.cursor.clone();
    for n in 0..2u64 {
        final_snapshot.reference.journal_seq += 1;
        final_snapshot.reference.block.number_or_slot += 1;
        final_snapshot.reference.block.parent_hash = final_snapshot.reference.block.hash.clone();
        final_snapshot.reference.block.hash = format!("0x{:064x}", 0x3030 + n);
        final_snapshot.reference.block.timestamp_ms += 1000;
        final_snapshot.pools[0].reserve0 =
            xone_domain::Amount::checked((1000100u64 + n).into()).unwrap();
        super::tests::set_pair_state(&mut final_snapshot, n + 1);
        target = producer
            .publish(
                &Unit {
                    normalized_facts: None,
                    kind: "BLOCK_COMMIT".into(),
                    snapshot: final_snapshot.clone(),
                },
                || Ok(()),
            )
            .unwrap();
    }
    let mut f = fixture(base.clone()).await;
    let (store_base, mut good) = {
        let s = f.state.lock().unwrap();
        let original: Catalog = serde_json::from_slice(&s.catalog).unwrap();
        let mut c = catalog(&base, final_snapshot.reference.clone(), target.clone());
        c.checkpoint = original;
        (
            f.api
                .config
                .config
                .journal
                .checkpoint_store
                .as_ref()
                .unwrap()
                .base_url
                .clone(),
            c,
        )
    };
    {
        let cfg = &mut Arc::get_mut(&mut f.api.config).unwrap().config;
        cfg.chains.retain(|c| c.key == "evm:31337");
        cfg.journal.transport = "kafka".into();
        cfg.journal.kafka.brokers = vec![broker];
    }
    {
        let mut s = f.state.lock().unwrap();
        s.recovery = Some(serde_json::to_vec(&good).unwrap());
    }
    // Missing attested boundary cannot expose the downloaded baseline or first delta.
    {
        let mut s = f.state.lock().unwrap();
        s.mode = "replay-revoked".into();
    }
    assert!(f
        .api
        .replay_remote_checkpoint(&f.owner, "evm:31337")
        .await
        .is_err());
    assert!(f.api.replica.view("evm:31337").is_err());
    {
        let mut s = f.state.lock().unwrap();
        s.mode.clear();
        s.recovery_reads = 0;
    }
    let (staged, reader, _) = f
        .api
        .replay_remote_checkpoint(&f.owner, "evm:31337")
        .await
        .unwrap();
    assert_eq!(staged.snapshot.reference, final_snapshot.reference);
    assert_eq!(staged.cursor, target);
    assert_eq!(staged.snapshot.pools, final_snapshot.pools);
    assert!(reader.at_committed_boundary());
    assert!(
        f.api.replica.view("evm:31337").is_err(),
        "staging leaked intermediate state"
    );
    drop(reader);
    // A lower configured frame budget cannot run an unbounded recovery tail.
    let old_budget = f.api.config.config.journal.kafka.max_tail_records;
    Arc::get_mut(&mut f.api.config)
        .unwrap()
        .config
        .journal
        .kafka
        .max_tail_records = 1;
    assert!(f
        .api
        .replay_remote_checkpoint(&f.owner, "evm:31337")
        .await
        .is_err());
    assert!(f.api.replica.view("evm:31337").is_err());
    Arc::get_mut(&mut f.api.config)
        .unwrap()
        .config
        .journal
        .kafka
        .max_tail_records = old_budget;
    // A target in the middle of an atomic unit is rejected, even with an otherwise valid catalogue.
    good.head_cursor.next_offset = (target.offset - 1).to_string();
    {
        let mut s = f.state.lock().unwrap();
        s.recovery = Some(serde_json::to_vec(&good).unwrap());
        s.recovery_reads = 0;
    }
    assert!(f
        .api
        .replay_remote_checkpoint(&f.owner, "evm:31337")
        .await
        .is_err());
    assert!(f.api.replica.view("evm:31337").is_err());
    super::tests::recovery_quotes(&f.api, &final_snapshot, false).await;
    good.head_cursor.next_offset = target.offset.to_string();
    {
        let mut s = f.state.lock().unwrap();
        s.recovery = Some(serde_json::to_vec(&good).unwrap());
        s.recovery_reads = 0;
    }
    use tower::ServiceExt;
    let private = super::super::peer_checkpoint::private_handler(f.api.clone(), "archive-peer");
    let request = || {
        axum::http::Request::get("/internal/chains/evm:31337/archive-recovery-evidence")
            .header("authorization", "Bearer archive-peer")
            .body(axum::body::Body::empty())
            .unwrap()
    };
    assert_eq!(
        private.clone().oneshot(request()).await.unwrap().status(),
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    );
    let before_recovery = unix_ns().unwrap();
    f.api.sync_sources().await;
    assert_eq!(
        f.api.replica.view("evm:31337").unwrap().reference,
        final_snapshot.reference
    );
    assert_eq!(
        f.api
            .applied_cursors
            .lock()
            .unwrap()
            .get("evm:31337")
            .unwrap()
            .1,
        target
    );
    let response = private.oneshot(request()).await.unwrap();
    assert_eq!(response.status(), axum::http::StatusCode::OK);
    let archive: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 64 << 10)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(archive["manifest_sha256"], good.checkpoint.manifest_sha256);
    assert_eq!(archive["payload_sha256"], good.checkpoint.manifest.sha256);
    assert_eq!(
        archive["checkpoint_reference"],
        json!(base.snapshot.reference)
    );
    assert_eq!(archive["checkpoint_cursor"], json!(base.cursor));
    assert_eq!(
        archive["activated_reference"],
        json!(final_snapshot.reference)
    );
    assert_eq!(archive["activated_cursor"], json!(target));
    assert_eq!(
        archive["topic_id"],
        json!(f.api.kafka_topic_id("evm:31337").unwrap().unwrap())
    );
    let interval = archive["recovery_unix_ns"].as_array().unwrap();
    let started_at = interval[0].as_u64().unwrap();
    let finished_at = interval[1].as_u64().unwrap();
    assert!(
        before_recovery <= started_at
            && started_at < finished_at
            && finished_at <= unix_ns().unwrap()
    );
    use crate::address_baseline::{A, B};
    use super::tests::ALICE;
    let request = json!({"chainKey":"evm:31337","kind":"EXACT_IN","sellToken":A,"buyToken":B,"sellAmount":"1000","caller":ALICE,"recipient":ALICE,"slippageBps":100,"verification":"FAST"});
    let response = f
        .api
        .handler()
        .oneshot(
            axum::http::Request::builder()
                .method("POST")
                .uri("/v1/quote")
                .header("authorization", format!("Bearer {}", f.api.config.token))
                .body(axum::body::Body::from(
                    serde_json::to_vec(&request).unwrap(),
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let quote: Value = serde_json::from_slice(
        &axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap(),
    )
    .unwrap();
    assert_eq!(status, axum::http::StatusCode::OK, "{quote}");
    assert_eq!(quote["snapshotRef"], json!(final_snapshot.reference));
    assert_eq!(quote["consumedIn"], "1000");
    // The replayed reserve change must affect the integer quote (996 at base).
    assert_eq!(quote["grossBuyAmount"], "995");
    let quotes = super::tests::recovery_quotes(&f.api, &final_snapshot, true).await;
    if let Ok(directory) = std::env::var("XONE_REMOTE_CHECKPOINT_OUTPUT") {
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(std::path::Path::new(&directory).join("bounded-kafka-replay.json"),serde_json::to_vec_pretty(&json!({"checkpoint_ref":base.snapshot.reference,"checkpoint_cursor":base.cursor,"target_ref":final_snapshot.reference,"target_cursor":target,"quote":quote,"quotes":quotes,"store":store_base,"checks":["private_stage_no_public_view","revoked_final_catalog_rejected","partial_unit_boundary_rejected","normal_sync_and_http_quote"]})).unwrap()).unwrap();
    }
}
