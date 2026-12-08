//! Finite Yellowstone capture and offline replay of parser source archives.
use serde::Deserialize;
use serde_json::json;
use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use xone_solana_ingest::{
    async_frame_wal::StreamWalWriter,
    stream::{
        project_yellowstone, FrameWal, FrameWalLimits, StreamLimits, PROJECTION_SCHEMA_COMMIT,
    },
    yellowstone::{Subscription, TransportConfig},
};
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    chain_key: String,
    endpoint: String,
    source_id: String,
    token_file: Option<PathBuf>,
    wal_path: PathBuf,
    frame_limit: usize,
    max_frame_bytes: usize,
    max_wal_bytes: usize,
    max_wal_records: usize,
    connect_timeout_ms: u64,
    idle_timeout_ms: u64,
    allow_loopback_plaintext: bool,
    proto_commit: String,
}
fn load(path: &Path) -> Result<Config, String> {
    let raw = std::fs::read(path).map_err(|_| "SOURCE_CAPTURE_CONFIG_READ")?;
    if raw.len() > 65536 {
        return Err("SOURCE_CAPTURE_CONFIG_LIMIT".into());
    }
    let mut c: Config =
        serde_json::from_slice(&raw).map_err(|_| "SOURCE_CAPTURE_CONFIG_INVALID")?;
    if !c.chain_key.starts_with("solana:")
        || c.chain_key.len() <= 7
        || c.proto_commit != PROJECTION_SCHEMA_COMMIT
        || c.frame_limit == 0
        || c.frame_limit > c.max_wal_records
        || c.max_wal_records > 100000
        || c.max_wal_bytes > 1024 * 1024 * 1024
        || c.max_wal_bytes < c.max_frame_bytes
    {
        return Err("SOURCE_CAPTURE_CONFIG_CONSTRAINT".into());
    }
    let root = path.parent().ok_or("SOURCE_CAPTURE_CONFIG_PARENT")?;
    if c.wal_path.is_relative() {
        c.wal_path = root.join(c.wal_path)
    };
    if let Some(p) = c.token_file.as_mut() {
        if p.is_relative() {
            *p = root.join(&p)
        }
    }
    transport(&c).validate().map_err(|e| e.0)?;
    Ok(c)
}
fn transport(c: &Config) -> TransportConfig {
    TransportConfig {
        endpoint: c.endpoint.clone(),
        source_id: c.source_id.clone(),
        connect_timeout_ms: c.connect_timeout_ms,
        idle_timeout_ms: c.idle_timeout_ms,
        max_frame_bytes: c.max_frame_bytes,
        allow_loopback_plaintext: c.allow_loopback_plaintext,
    }
}
#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        eprintln!("{error}");
        std::process::exit(1)
    }
}
async fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if let Some(action @ ("--restore-history-gap-archive" | "--seal-history-gap-archive")) =
        args.get(1).map(String::as_str)
    {
        const USAGE: &str = "usage: source-evidence-rust [--restore-history-gap-archive|--seal-history-gap-archive] --config FILE --chain KEY --archive DIRECTORY --through ORDINAL --sha256 SHA256";
        let [_, _, config_flag, config, chain_flag, chain, archive_flag, archive, through_flag, through, hash_flag, sha256] = args.as_slice() else {
            return Err(USAGE.into());
        };
        if config_flag != "--config"
            || chain_flag != "--chain"
            || archive_flag != "--archive"
            || through_flag != "--through"
            || hash_flag != "--sha256"
        {
            return Err(USAGE.into());
        }
        let through = through.parse().map_err(|_| USAGE)?;
        let config = xone_config::load(config, "chain-parser-rust").map_err(|error| error.0)?;
        let restore = action == "--restore-history-gap-archive";
        let apply_archive = if restore {
            xone_solana_ingest::service::restore_history_gap_archive
        } else {
            xone_solana_ingest::service::seal_history_gap_archive
        };
        apply_archive(&config, chain, Path::new(archive), through, sha256)
            .map_err(|error| error.0)?;
        let mut report = json!({"chain_key": chain, "pin": {"ordinal": through, "sha256": sha256}});
        report[if restore { "archive_restored" } else { "archive_sealed" }] = json!(true);
        println!("{report}");
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--verify-committed-stream-source") {
        const USAGE: &str = "usage: source-evidence-rust --verify-committed-stream-source FILE --expected-unit-sha256 SHA256";
        let [_, _, path, flag, digest] = args.as_slice() else {
            return Err(USAGE.into());
        };
        if flag != "--expected-unit-sha256" {
            return Err(USAGE.into());
        }
        let report = xone_solana_ingest::verify_committed_stream_source(Path::new(path), digest)
            .map_err(|error| error.0)?;
        println!("{report}");
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--verify-discovery") {
        const USAGE: &str = "usage: source-evidence-rust --verify-discovery --config FILE --chain KEY --evidence FILE --checksum SHA256";
        let [_, _, config_flag, config, chain_flag, chain, evidence_flag, evidence, checksum_flag, checksum] = args.as_slice() else {
            return Err(USAGE.into());
        };
        if config_flag != "--config" || chain_flag != "--chain" || evidence_flag != "--evidence" || checksum_flag != "--checksum" {
            return Err(USAGE.into());
        }
        let config = xone_config::load(config, "chain-parser-rust").map_err(|e| e.0)?;
        let report = xone_solana_ingest::verify_discovery_export(&config, chain, Path::new(evidence), checksum).map_err(|e| e.0)?;
        println!("{report}");
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--verify-segment") {
        const USAGE: &str = "usage: source-evidence-rust --verify-segment --config FILE --chain KEY --segment DIRECTORY --checksum SHA256 [--bank SLOT --blockhash HASH]";
        let [_, _, config_flag, config, chain_flag, chain, segment_flag, segment, checksum_flag, checksum, selection @ ..] =
            args.as_slice()
        else {
            return Err(USAGE.into());
        };
        if config_flag != "--config"
            || chain_flag != "--chain"
            || segment_flag != "--segment"
            || checksum_flag != "--checksum"
        {
            return Err(USAGE.into());
        }
        let config = xone_config::load(config, "chain-parser-rust").map_err(|e| e.0)?;
        let report = match selection {
            [] => xone_solana_ingest::verify_archived_segment(
                &config,
                chain,
                Path::new(segment),
                checksum,
            ),
            [flag, slot, hash_flag, hash] if flag == "--bank" && hash_flag == "--blockhash" => {
                xone_solana_ingest::verify_archived_bank(
                    &config,
                    chain,
                    Path::new(segment),
                    checksum,
                    slot.parse().map_err(|_| USAGE)?,
                    hash,
                )
            }
            _ => return Err(USAGE.into()),
        }
        .map_err(|e| e.0)?;
        println!("{report}");
        return Ok(());
    }
    if matches!(args.get(1).map(String::as_str), Some("--verify-bank-pair" | "--verify-scope-handoff")) {
        use xone_solana_ingest::{verify_archived_bank_pair, verify_archived_scope_handoff, ArchivedBankPin};

        const USAGE: &str = "usage: source-evidence-rust [--verify-bank-pair | --verify-scope-handoff] --config FILE --chain KEY --first DIRECTORY SHA256 SLOT HASH --second DIRECTORY SHA256 SLOT HASH";
        let [_, mode, config_flag, config, chain_flag, chain, first_flag, first_segment, first_checksum, first_slot, first_hash, second_flag, second_segment, second_checksum, second_slot, second_hash] =
            args.as_slice()
        else {
            return Err(USAGE.into());
        };
        if config_flag != "--config"
            || chain_flag != "--chain"
            || first_flag != "--first"
            || second_flag != "--second"
        {
            return Err(USAGE.into());
        }
        let config = xone_config::load(config, "chain-parser-rust").map_err(|e| e.0)?;
        let pins = [
            ArchivedBankPin {
                segment: Path::new(first_segment),
                checksum: first_checksum,
                slot: first_slot.parse().map_err(|_| USAGE)?,
                blockhash: first_hash,
            },
            ArchivedBankPin {
                segment: Path::new(second_segment),
                checksum: second_checksum,
                slot: second_slot.parse().map_err(|_| USAGE)?,
                blockhash: second_hash,
            },
        ];
        let reports = if mode == "--verify-scope-handoff" {
            verify_archived_scope_handoff(&config, chain, &pins)
        } else {
            verify_archived_bank_pair(&config, chain, &pins)
        }
        .map_err(|e| e.0)?;
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(&reports).map_err(|_| "WAL_ARCHIVED_BANK_OUTPUT")?;
        stdout.write_all(b"\n").map_err(|_| "WAL_ARCHIVED_BANK_OUTPUT")?;
        return Ok(());
    }
    if args.get(1).map(String::as_str) == Some("--replay-rpc") {
        const USAGE: &str =
            "usage: source-evidence-rust --replay-rpc --config FILE --chain KEY [--read NUMBER]";
        let [_, _, config_flag, path, chain_flag, key, selection @ ..] = args.as_slice() else {
            return Err(USAGE.into());
        };
        if config_flag != "--config" || chain_flag != "--chain" {
            return Err(USAGE.into());
        }
        let number = match selection {
            [] => None,
            [flag, value] if flag == "--read" => Some(value.parse::<u64>().map_err(|_| USAGE)?),
            _ => return Err(USAGE.into()),
        };
        let config = xone_config::load(path, "chain-parser-rust").map_err(|e| e.0)?;
        let chain = config
            .config
            .chains
            .iter()
            .find(|c| &c.key == key)
            .ok_or("UNKNOWN_CHAIN")?;
        let (directory, limits) =
            xone_solana_ingest::source_wal::configured_wal(&config, &chain.key);
        let (snapshot, number, read) =
            xone_solana_ingest::rpc::replay_baseline(&directory, chain, limits, number)
                .await
                .map_err(|e| e.0)?;
        println!(
            "{}",
            json!({"scope":"offline-rpc-baseline-read", "evidence_only":true, "read_number":number, "read":read, "snapshot":snapshot})
        );
        return Ok(());
    }
    if args.len() != 3 && args.len() != 4
        || args.get(1).map(String::as_str) != Some("--config")
        || args.len() == 4 && args[3] != "--check-config"
    {
        return Err("usage: source-evidence-rust --config FILE [--check-config]".into());
    }
    let c = load(Path::new(&args[2]))?;
    if args.len() == 4 {
        println!(
            "{}",
            json!({"valid":true,"scope":"finite-read-only-raw-stream-capture","ready":false})
        );
        return Ok(());
    }
    let token = if let Some(path) = &c.token_file {
        let meta = std::fs::symlink_metadata(path).map_err(|_| "SOURCE_CAPTURE_TOKEN_READ")?;
        if !meta.is_file() || meta.len() > 4096 {
            return Err("SOURCE_CAPTURE_TOKEN_PERMISSIONS".into());
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                return Err("SOURCE_CAPTURE_TOKEN_PERMISSIONS".into());
            }
        }
        Some(
            std::fs::read_to_string(path)
                .map_err(|_| "SOURCE_CAPTURE_TOKEN_READ")?
                .trim()
                .to_owned(),
        )
    } else {
        None
    };
    let wal = FrameWal::open(
        &c.wal_path,
        &c.chain_key,
        FrameWalLimits {
            max_frame_bytes: c.max_frame_bytes,
            max_total_bytes: c.max_wal_bytes,
            max_records: c.max_wal_records,
        },
    )
    .map_err(|e| e.0)?;
    let session = format!(
        "capture-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| "SOURCE_CAPTURE_CLOCK")?
            .as_nanos()
    );
    let generation = wal.generation();
    let writer = StreamWalWriter::open(wal, c.idle_timeout_ms).map_err(|e| e.0)?;
    let mut subscription = Subscription::connect(transport(&c), session, token.as_deref(), None)
        .await
        .map_err(|e| e.0)?;
    let mut captured = 0;
    let mut last_cursor = None;
    while captured < c.frame_limit {
        let record = subscription.capture_next(&writer).await.map_err(|e| e.0)?;
        // Parser errors leave the exact source frame and cursor in durable WAL.
        project_yellowstone(
            &record,
            StreamLimits {
                max_bytes: c.max_frame_bytes,
                max_slots: 32,
                max_updates: 100000,
            },
        )
        .map_err(|e| e.0)?;
        subscription.respond_to_ping(&record).map_err(|e| e.0)?;
        last_cursor = Some(record.cursor);
        captured += 1;
    }
    writer.close().await.map_err(|e| e.0)?;
    println!(
        "{}",
        json!({"passed":true,"scope":"finite-captured-protobuf-frames-only","chain_key":c.chain_key,"frames":captured,"wal_generation":generation,"last_sequence":last_cursor.map(|c|c.sequence),"chain_identity_verified":false,"account_bank_completeness_verified":false,"ready":false,"r03_complete":false})
    );
    Ok(())
}
