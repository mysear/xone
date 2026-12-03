//! Standalone offline quote replay. It never starts the Router service.
use serde::de::DeserializeOwned;
use std::{io::Read, path::Path};
use xone_domain::{err, Result};

fn read<T: DeserializeOwned>(path: &Path, max_bytes: u64) -> Result<T> {
    let bad = || err("HISTORICAL_QUOTE_INPUT_FILE");
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path).map_err(|_| bad())?;
    let metadata = file.metadata().map_err(|_| bad())?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return Err(bad());
    }
    let mut bytes = Vec::new();
    file.take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| bad())?;
    if bytes.len() as u64 > max_bytes {
        return Err(bad());
    }
    serde_json::from_slice(&bytes).map_err(|_| err("HISTORICAL_QUOTE_INPUT_JSON"))
}

fn run() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let usage = || {
        err("usage: xone-historical-solana-quote --config ROUTER --bank-report REPORT --archive-sha256 HASH --evidence-sha256 HASH --requests FILE [--route-authority FILE]")
    };
    let [_, config_flag, path, report_flag, report, archive_flag, archive, evidence_flag, evidence, requests_flag, requests, extra @ ..] =
        args.as_slice()
    else {
        return Err(usage());
    };
    if [
        config_flag,
        report_flag,
        archive_flag,
        evidence_flag,
        requests_flag,
    ] != [
        "--config",
        "--bank-report",
        "--archive-sha256",
        "--evidence-sha256",
        "--requests",
    ] {
        return Err(usage());
    }
    let authority = match extra {
        [] => None,
        [flag, file] if flag == "--route-authority" => Some(read(Path::new(file), 1024)?),
        _ => return Err(usage()),
    };
    let requests: Vec<serde_json::Value> = read(Path::new(requests), 256 << 10)?;
    xone_quote_api::historical_quote::validate_request_batch(&requests)?;
    let config = xone_config::load(path, "dex-router")?;
    let result = xone_quote_api::historical_quote::replay_with_authority(
        &config,
        read(Path::new(report), 32 << 20)?,
        archive,
        evidence,
        requests,
        authority,
    )?;
    println!("{result}");
    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{}", error.0);
        std::process::exit(1);
    }
}
