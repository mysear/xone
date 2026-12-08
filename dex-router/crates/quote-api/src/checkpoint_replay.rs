//! Offline replay of the normal immutable checkpoint format into a fresh Router
//! replica. File pins do not establish current owner authority or Kafka placement.

use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufWriter, Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use xone_domain::{err, protocols, Gap, HistoryGapArchiveRef, Pool, Result, Snapshot, SnapshotRef};
use xone_kafka_transport::{checkpoint, decode_unit, encode_unit, Bootstrap, Cursor};
use xone_state_replica::Replica;

const MAX_MANIFEST_BYTES: usize = 64 << 10;
const MAX_REPORT_BYTES: usize = 4 << 20;
const MAX_POOL_STATE_BYTES: usize = 128 << 20;
static NEXT_POOL_STATE_FILE: AtomicU64 = AtomicU64::new(0);

#[derive(Serialize)]
struct PoolIdentity<'a> {
    pool_id: &'a str,
    protocol: &'a str,
    adapter_version: &'a str,
}

#[derive(Serialize)]
struct Report<'a> {
    version: u32,
    scope: &'static str,
    manifest_sha256: &'a str,
    payload_sha256: &'a str,
    journal_unit_sha256: Option<&'a str>,
    journal_unit_kind: Option<&'a str>,
    reference: &'a SnapshotRef,
    cursor: &'a Cursor,
    history_gaps: &'a [Gap],
    #[serde(skip_serializing_if = "Option::is_none")]
    history_gap_archive: Option<&'a HistoryGapArchiveRef>,
    pools: Vec<PoolIdentity<'a>>,
    quote_view_id: &'a str,
    graph_version: u64,
}

#[derive(Serialize)]
struct PoolState<'a> {
    version: u32,
    scope: &'static str,
    payload_sha256: &'a str,
    reference: &'a SnapshotRef,
    pools: &'a [&'a Pool],
}

struct StagedPoolState(PathBuf);

impl Drop for StagedPoolState {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

struct PoolStateWriter {
    file: BufWriter<File>,
    remaining: usize,
    exceeded: bool,
}

impl Write for PoolStateWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.remaining {
            self.exceeded = true;
            return Err(io::Error::other(
                "checkpoint pool state exceeds the allowed size",
            ));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

fn stage_pool_state(parent: &Path, output_name: &OsStr) -> Result<(StagedPoolState, File)> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    for _ in 0..64 {
        let name = format!(
            ".router-checkpoint-pool-state-{}-{}",
            std::process::id(),
            NEXT_POOL_STATE_FILE.fetch_add(1, Ordering::Relaxed)
        );
        if OsStr::new(&name) == output_name {
            continue;
        }
        let path = parent.join(name);
        match options.open(&path) {
            Ok(file) => return Ok((StagedPoolState(path), file)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(err("ROUTER_CHECKPOINT_POOL_STATE_WRITE")),
        }
    }
    Err(err("ROUTER_CHECKPOINT_POOL_STATE_WRITE"))
}

fn publish_pool_state(path: &Path, state: &PoolState<'_>, limit: usize) -> Result<()> {
    let output_name = path
        .file_name()
        .ok_or_else(|| err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT"))?;
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !fs::symlink_metadata(parent).is_ok_and(|meta| meta.is_dir()) {
        return Err(err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT"));
    }
    match fs::symlink_metadata(path) {
        Ok(_) => return Err(err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT_EXISTS")),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(_) => return Err(err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT")),
    }

    let (temporary, file) = stage_pool_state(parent, output_name)?;
    let mut writer = PoolStateWriter {
        file: BufWriter::new(file),
        remaining: limit,
        exceeded: false,
    };
    if serde_json::to_writer(&mut writer, state).is_err() || writer.write_all(b"\n").is_err() {
        return Err(err(if writer.exceeded {
            "ROUTER_CHECKPOINT_POOL_STATE_LIMIT"
        } else {
            "ROUTER_CHECKPOINT_POOL_STATE_WRITE"
        }));
    }
    writer
        .flush()
        .and_then(|_| writer.file.get_ref().sync_all())
        .map_err(|_| err("ROUTER_CHECKPOINT_POOL_STATE_WRITE"))?;
    drop(writer);
    // The final path is published atomically only when it is still absent.
    fs::hard_link(&temporary.0, path).map_err(|e| {
        if e.kind() == io::ErrorKind::AlreadyExists {
            err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT_EXISTS")
        } else {
            err("ROUTER_CHECKPOINT_POOL_STATE_OUTPUT")
        }
    })?;
    drop(temporary);
    #[cfg(unix)]
    File::open(parent)
        .and_then(|directory| directory.sync_all())
        .map_err(|_| err("ROUTER_CHECKPOINT_POOL_STATE_WRITE"))?;
    Ok(())
}

fn read_bounded(path: &Path, limit: usize) -> Result<Vec<u8>> {
    let mut options = OpenOptions::new();
    options.read(true);
    // Fail closed on a symlink, and avoid a blocking open if a path resolves
    // to a FIFO. Only the opened regular file is read.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options
        .open(path)
        .map_err(|_| err("ROUTER_CHECKPOINT_REPLAY_FILE"))?;
    let meta = file
        .metadata()
        .map_err(|_| err("ROUTER_CHECKPOINT_REPLAY_FILE"))?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > limit as u64 {
        return Err(err("ROUTER_CHECKPOINT_REPLAY_FILE_LIMIT"));
    }
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| err("ROUTER_CHECKPOINT_REPLAY_FILE"))?;
    if bytes.is_empty() || bytes.len() > limit {
        return Err(err("ROUTER_CHECKPOINT_REPLAY_FILE_LIMIT"));
    }
    Ok(bytes)
}

fn verify_unit(raw: &[u8], pin: &str, snapshot: &Snapshot) -> Result<String> {
    if hex::encode(Sha256::digest(raw)) != pin {
        return Err(err("ROUTER_CHECKPOINT_JOURNAL_UNIT_CHECKSUM"));
    }
    let unit = decode_unit(raw)?;
    if !matches!(
        unit.kind.as_str(),
        "ONLINE_BASELINE_COMMIT" | "BLOCK_COMMIT" | "REORG_COMMIT"
    ) {
        return Err(err("ROUTER_CHECKPOINT_JOURNAL_UNIT_KIND"));
    }
    if encode_unit(&unit)? != raw {
        return Err(err("ROUTER_CHECKPOINT_JOURNAL_UNIT_NONCANONICAL"));
    }
    if &unit.snapshot != snapshot {
        return Err(err("ROUTER_CHECKPOINT_JOURNAL_SNAPSHOT_MISMATCH"));
    }
    Ok(unit.kind)
}

pub fn verify(
    manifest_path: &Path,
    manifest_sha256: &str,
    payload_path: &Path,
    payload_sha256: &str,
    journal_unit: Option<(&Path, &str)>,
) -> Result<Vec<u8>> {
    verify_with_pool_state(
        manifest_path,
        manifest_sha256,
        payload_path,
        payload_sha256,
        journal_unit,
        None,
    )
}

pub fn verify_with_pool_state(
    manifest_path: &Path,
    manifest_sha256: &str,
    payload_path: &Path,
    payload_sha256: &str,
    journal_unit: Option<(&Path, &str)>,
    pool_state_out: Option<&Path>,
) -> Result<Vec<u8>> {
    let manifest = read_bounded(manifest_path, MAX_MANIFEST_BYTES)?;
    let metadata = checkpoint::parse_manifest(&manifest, manifest_sha256, checkpoint::MAX_BYTES)?;
    if metadata.sha256 != payload_sha256 {
        return Err(err("ROUTER_CHECKPOINT_PAYLOAD_PIN_MISMATCH"));
    }
    let payload = read_bounded(payload_path, metadata.size as usize)?;
    let boot = checkpoint::decode(&manifest, &payload, manifest_sha256, checkpoint::MAX_BYTES)?;
    let journal = journal_unit
        .map(|(path, pin)| {
            let raw = read_bounded(path, checkpoint::MAX_BYTES)?;
            verify_unit(&raw, pin, &boot.snapshot).map(|kind| (pin, kind))
        })
        .transpose()?;
    report(
        boot,
        manifest_sha256,
        payload_sha256,
        journal.as_ref().map(|(pin, kind)| (*pin, kind.as_str())),
        pool_state_out,
    )
}

fn report(
    boot: Bootstrap,
    manifest_sha256: &str,
    payload_sha256: &str,
    journal: Option<(&str, &str)>,
    pool_state_out: Option<&Path>,
) -> Result<Vec<u8>> {
    let reference = &boot.snapshot.reference;
    let chain = reference.block.chain_key.clone();
    let owner = if chain.starts_with("evm:") {
        "chain-parser-go"
    } else {
        // The wire decoder already restricts chain keys to EVM and Solana.
        "chain-parser-rust"
    };
    if reference.owner_service != owner || reference.owner_assignment_version == 0 {
        return Err(err("ROUTER_CHECKPOINT_OWNER"));
    }
    if boot.snapshot.pools.iter().any(|pool| {
        protocols::protocol(&pool.protocol).is_none() && pool.protocol != "fixture-cpmm"
    }) {
        return Err(err("ROUTER_CHECKPOINT_PROTOCOL_UNSUPPORTED"));
    }
    let replica = Replica::new(vec![(
        chain.clone(),
        owner.into(),
        reference.owner_assignment_version,
    )]);
    replica.restore_owner_checkpoint(boot.snapshot)?;
    let view = replica.view(&chain)?;
    let mut pools: Vec<_> = view.pools.iter().collect();
    pools.sort_unstable_by(|a, b| a.pool_id.cmp(&b.pool_id));
    let pool_identities = pools
        .iter()
        .map(|pool| PoolIdentity {
            pool_id: &pool.pool_id,
            protocol: &pool.protocol,
            adapter_version: &pool.adapter_version,
        })
        .collect();
    let mut raw = serde_json::to_vec(&Report {
        version: 1,
        scope: "ROUTER_OFFLINE_CHECKPOINT_REPLAY",
        manifest_sha256,
        payload_sha256,
        journal_unit_sha256: journal.map(|(pin, _)| pin),
        journal_unit_kind: journal.map(|(_, kind)| kind),
        reference: &view.reference,
        cursor: &boot.cursor,
        history_gaps: &view.history_gaps,
        history_gap_archive: view.history_gap_archive.as_ref(),
        pools: pool_identities,
        quote_view_id: &view.view_id,
        graph_version: view.graph_version,
    })
    .map_err(|_| err("ROUTER_CHECKPOINT_REPLAY_REPORT"))?;
    if raw.len() >= MAX_REPORT_BYTES {
        return Err(err("ROUTER_CHECKPOINT_REPLAY_REPORT_LIMIT"));
    }
    raw.push(b'\n');
    if let Some(path) = pool_state_out {
        publish_pool_state(
            path,
            &PoolState {
                version: 1,
                scope: "ROUTER_OFFLINE_CHECKPOINT_POOL_STATE",
                payload_sha256,
                reference: &view.reference,
                pools: &pools,
            },
            MAX_POOL_STATE_BYTES,
        )?;
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::fs;
    use xone_domain::{scope_hash, BlockRef, HistoryGapArchiveRef, Pool, SCHEMA_VERSION};
    use xone_kafka_transport::Unit;

    fn bootstrap() -> Bootstrap {
        let chain = "evm:31337";
        let pool: Pool = serde_json::from_value(json!({
            "chain_key": chain,
            "pool_id": "fixture-pool",
            "protocol": "fixture-cpmm",
            "token0": "A",
            "token1": "B",
            "reserve0": "1000",
            "reserve1": "2000",
            "fee_numerator": 3,
            "fee_denominator": 1000,
            "adapter_version": "fixture/1",
            "token_behavior": "standard",
        }))
        .unwrap();
        Bootstrap {
            snapshot: Snapshot {
                reference: SnapshotRef {
                    block: BlockRef {
                        chain_key: chain.into(),
                        number_or_slot: 4,
                        hash: format!("0x{}", "1".repeat(64)),
                        parent_hash: format!("0x{}", "2".repeat(64)),
                        timestamp_ms: 4000,
                    },
                    schema_version: SCHEMA_VERSION,
                    owner_service: "chain-parser-go".into(),
                    owner_assignment_version: 1,
                    writer_epoch: 2,
                    canonical_epoch: 1,
                    online_generation: 2,
                    journal_seq: 7,
                    scope_hash: scope_hash(std::slice::from_ref(&pool)).unwrap(),
                    adapter_set_hash: "3".repeat(64),
                },
                pools: vec![pool],
                history_gaps: vec![Gap {
                    from: 2,
                    to: 3,
                    reason: "HEAD_FIRST".into(),
                }],
                history_gap_archive: None,
                source: "fixture".into(),
            },
            cursor: Cursor {
                topic: "test.checkpoint".into(),
                partition: 0,
                offset: 24,
            },
        }
    }

    fn unit(boot: &Bootstrap) -> Unit {
        Unit {
            normalized_facts: None,
            kind: "ONLINE_BASELINE_COMMIT".into(),
            snapshot: boot.snapshot.clone(),
        }
    }

    fn digest(raw: &[u8]) -> String {
        hex::encode(Sha256::digest(raw))
    }

    #[test]
    fn pinned_checkpoint_installs_a_view_and_reconciles_the_journal_unit() {
        let boot = bootstrap();
        let (manifest, manifest_raw, payload) =
            checkpoint::local::encode(&boot, checkpoint::MAX_BYTES).unwrap();
        let journal = encode_unit(&unit(&boot)).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let manifest_path = directory.path().join("manifest.json");
        let payload_path = directory.path().join("bootstrap.pb");
        let journal_path = directory.path().join("unit.pb");
        fs::write(&manifest_path, &manifest_raw).unwrap();
        fs::write(&payload_path, &payload).unwrap();
        fs::write(&journal_path, &journal).unwrap();
        let manifest_pin = digest(&manifest_raw);
        let pin = digest(&journal);
        let output = verify(
            &manifest_path,
            &manifest_pin,
            &payload_path,
            &manifest.sha256,
            Some((&journal_path, &pin)),
        )
        .unwrap();
        let result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(result["reference"], json!(boot.snapshot.reference));
        assert_eq!(result["cursor"], json!(boot.cursor));
        assert_eq!(result["history_gaps"], json!(boot.snapshot.history_gaps));
        assert!(result["history_gap_archive"].is_null());
        assert_eq!(result["graph_version"], 1);
        assert_eq!(
            result["pools"],
            json!([{"pool_id":"fixture-pool","protocol":"fixture-cpmm","adapter_version":"fixture/1"}])
        );
        assert_eq!(result["journal_unit_sha256"], pin);
        assert_eq!(result["journal_unit_kind"], "ONLINE_BASELINE_COMMIT");
        let pool_state_path = directory.path().join("pool-state.json");
        assert_eq!(
            verify_with_pool_state(
                &manifest_path,
                &manifest_pin,
                &payload_path,
                &manifest.sha256,
                Some((&journal_path, &pin)),
                Some(&pool_state_path),
            )
            .unwrap(),
            output
        );
        let exported = fs::read(&pool_state_path).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&exported).unwrap(),
            json!({
                "version": 1,
                "scope": "ROUTER_OFFLINE_CHECKPOINT_POOL_STATE",
                "payload_sha256": manifest.sha256,
                "reference": boot.snapshot.reference,
                "pools": boot.snapshot.pools,
            })
        );
        assert_eq!(
            verify_with_pool_state(
                &manifest_path,
                &manifest_pin,
                &payload_path,
                &manifest.sha256,
                Some((&journal_path, &pin)),
                Some(&pool_state_path),
            )
            .unwrap_err()
            .0,
            "ROUTER_CHECKPOINT_POOL_STATE_OUTPUT_EXISTS"
        );
        assert_eq!(fs::read(&pool_state_path).unwrap(), exported);
        let rejected = directory.path().join("rejected.json");
        assert_eq!(
            verify_with_pool_state(
                &manifest_path,
                &manifest_pin,
                &payload_path,
                &manifest.sha256,
                Some((&journal_path, &"0".repeat(64))),
                Some(&rejected),
            )
            .unwrap_err()
            .0,
            "ROUTER_CHECKPOINT_JOURNAL_UNIT_CHECKSUM"
        );
        assert!(!rejected.exists());
        assert_eq!(
            verify(
                &manifest_path,
                &manifest_pin,
                &payload_path,
                &"0".repeat(64),
                None,
            )
            .unwrap_err()
            .0,
            "ROUTER_CHECKPOINT_PAYLOAD_PIN_MISMATCH"
        );
    }

    #[test]
    fn pool_state_size_limit_includes_newline_and_leaves_no_partial_destination() {
        let boot = bootstrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("pool-state.json");
        let state = PoolState {
            version: 1,
            scope: "ROUTER_OFFLINE_CHECKPOINT_POOL_STATE",
            payload_sha256: "unused",
            reference: &boot.snapshot.reference,
            pools: &[&boot.snapshot.pools[0]],
        };
        let encoded_len = serde_json::to_vec(&state).unwrap().len();
        assert_eq!(
            publish_pool_state(&path, &state, encoded_len)
                .unwrap_err()
                .0,
            "ROUTER_CHECKPOINT_POOL_STATE_LIMIT"
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 0);
        publish_pool_state(&path, &state, encoded_len + 1).unwrap();
        assert_eq!(fs::metadata(&path).unwrap().len() as usize, encoded_len + 1);
    }

    #[cfg(unix)]
    #[test]
    fn pool_state_output_does_not_follow_symlinks() {
        use std::os::unix::fs::symlink;

        let boot = bootstrap();
        let directory = tempfile::tempdir().unwrap();
        let target = directory.path().join("not-created.json");
        let link = directory.path().join("pool-state.json");
        symlink(&target, &link).unwrap();
        let state = PoolState {
            version: 1,
            scope: "ROUTER_OFFLINE_CHECKPOINT_POOL_STATE",
            payload_sha256: "unused",
            reference: &boot.snapshot.reference,
            pools: &[&boot.snapshot.pools[0]],
        };
        assert_eq!(
            publish_pool_state(&link, &state, MAX_POOL_STATE_BYTES)
                .unwrap_err()
                .0,
            "ROUTER_CHECKPOINT_POOL_STATE_OUTPUT_EXISTS"
        );
        assert_eq!(fs::read_link(&link).unwrap(), target);
        assert!(!target.exists());

        let real_directory = directory.path().join("real");
        fs::create_dir(&real_directory).unwrap();
        let directory_link = directory.path().join("alias");
        symlink(&real_directory, &directory_link).unwrap();
        assert_eq!(
            publish_pool_state(
                &directory_link.join("export.json"),
                &state,
                MAX_POOL_STATE_BYTES
            )
            .unwrap_err()
            .0,
            "ROUTER_CHECKPOINT_POOL_STATE_OUTPUT"
        );
        assert!(!real_directory.join("export.json").exists());
    }

    #[test]
    fn solana_checkpoint_reconciles_and_preserves_the_history_gap_archive_pin() {
        let mut snapshot: Snapshot =
            serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json"))
                .unwrap();
        assert!(snapshot.history_gap_archive.is_none());
        let archive = HistoryGapArchiveRef {
            through: 128,
            sha256: "a".repeat(64),
        };
        snapshot.history_gap_archive = Some(archive.clone());
        snapshot.history_gaps.push(Gap {
            from: 799_990,
            to: 799_999,
            reason: "FINALIZED_RPC_HISTORY_GAP".into(),
        });
        let boot = Bootstrap {
            snapshot,
            cursor: Cursor {
                topic: "test.solana-history-gap-checkpoint".into(),
                partition: 0,
                offset: 48,
            },
        };
        let (manifest, manifest_raw, payload) =
            checkpoint::local::encode(&boot, checkpoint::MAX_BYTES).unwrap();
        let manifest_pin = digest(&manifest_raw);
        let decoded = checkpoint::decode(
            &manifest_raw,
            &payload,
            &manifest_pin,
            checkpoint::MAX_BYTES,
        )
        .unwrap();
        assert_eq!(decoded.snapshot, boot.snapshot);
        assert_eq!(decoded.cursor, boot.cursor);
        let journal = encode_unit(&unit(&boot)).unwrap();
        let journal_pin = digest(&journal);
        assert_eq!(decode_unit(&journal).unwrap().snapshot, boot.snapshot);

        let directory = tempfile::tempdir().unwrap();
        let manifest_path = directory.path().join("manifest.json");
        let payload_path = directory.path().join("bootstrap.pb");
        let journal_path = directory.path().join("unit.pb");
        fs::write(&manifest_path, &manifest_raw).unwrap();
        fs::write(&payload_path, &payload).unwrap();
        fs::write(&journal_path, &journal).unwrap();
        let output = verify(
            &manifest_path,
            &manifest_pin,
            &payload_path,
            &manifest.sha256,
            Some((&journal_path, &journal_pin)),
        )
        .unwrap();
        let result: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(result["history_gap_archive"], json!(archive));
        assert_eq!(result["history_gaps"], json!(boot.snapshot.history_gaps));
        assert_eq!(result["reference"], json!(boot.snapshot.reference));
        assert_eq!(result["cursor"], json!(boot.cursor));
        assert_eq!(result["journal_unit_sha256"], journal_pin);

        let mismatched_pin = HistoryGapArchiveRef {
            through: archive.through,
            sha256: "b".repeat(64),
        };
        for unexpected in [None, Some(mismatched_pin)] {
            let mut wrong = unit(&boot);
            wrong.snapshot.history_gap_archive = unexpected;
            let raw = encode_unit(&wrong).unwrap();
            fs::write(&journal_path, &raw).unwrap();
            assert_eq!(
                verify(
                    &manifest_path,
                    &manifest_pin,
                    &payload_path,
                    &manifest.sha256,
                    Some((&journal_path, &digest(&raw))),
                )
                .unwrap_err()
                .0,
                "ROUTER_CHECKPOINT_JOURNAL_SNAPSHOT_MISMATCH"
            );
        }
    }

    #[test]
    fn journal_requires_a_serving_kind_and_the_entire_exact_canonical_snapshot() {
        let boot = bootstrap();
        let mut different = unit(&boot);
        different.snapshot.pools[0].reserve0 = different.snapshot.pools[0].reserve1.clone();
        let raw = encode_unit(&different).unwrap();
        assert_eq!(
            verify_unit(&raw, &digest(&raw), &boot.snapshot)
                .unwrap_err()
                .0,
            "ROUTER_CHECKPOINT_JOURNAL_SNAPSHOT_MISMATCH"
        );
        different.kind = "ONLINE_SCOPE_REVOKED".into();
        let raw = encode_unit(&different).unwrap();
        assert_eq!(
            verify_unit(&raw, &digest(&raw), &boot.snapshot)
                .unwrap_err()
                .0,
            "ROUTER_CHECKPOINT_JOURNAL_UNIT_KIND"
        );
        let mut raw = encode_unit(&unit(&boot)).unwrap();
        // A valid unknown protobuf field changes the raw bytes while decoding
        // to exactly the same supported Unit.
        raw.extend([0xf8, 0x07, 0x01]);
        assert_eq!(
            verify_unit(&raw, &digest(&raw), &boot.snapshot)
                .unwrap_err()
                .0,
            "ROUTER_CHECKPOINT_JOURNAL_UNIT_NONCANONICAL"
        );
    }

    #[test]
    fn replica_rejects_graph_without_searchable_state() {
        let mut boot = bootstrap();
        boot.snapshot.pools[0].token_behavior = "unsupported".into();
        assert_eq!(
            report(boot, "unused", "unused", None, None).unwrap_err().0,
            "NO_QUOTE_CAPABLE_SCOPE"
        );
    }
}
