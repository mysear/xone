#[cfg(not(any(
    target_env = "msvc",
    target_family = "wasm",
    target_os = "fuchsia",
    target_os = "redox"
)))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!(
            "{}",
            serde_json::json!({"timestamp_ms":xone_observability::now_ms(),"service":"dex-router","role":"startup","level":"error","event":"service_start_failed","config_release":"unavailable","config_public_hash":"","fields":{"error_code":e.0}})
        );
        std::process::exit(1);
    }
}
async fn run() -> xone_domain::Result<()> {
    let args = std::env::args().collect::<Vec<_>>();
    if args.len() == 2 && args[1] == "--evm-simulation-worker" {
        return xone_simulation::worker::run_stdio();
    }
    if args
        .get(1)
        .is_some_and(|arg| arg == "--verify-routing-checkpoint")
    {
        return verify_routing_checkpoint(&args[2..]);
    }
    let (path, check) = xone_config::cli_args()?;
    let config = xone_config::load(path, "dex-router")?;
    config.validate_workload_chain()?;
    if check {
        println!(
            "{}",
            serde_json::json!({"service":"dex-router","valid":true,"public_hash":config.public_hash,"economic_hash":config.economic_hash})
        );
        return Ok(());
    }
    xone_quote_api::run(config).await
}

fn verify_routing_checkpoint(args: &[String]) -> xone_domain::Result<()> {
    use std::{collections::BTreeMap, io::Write, path::Path};
    use xone_domain::err;

    let invalid = || err("ROUTER_CHECKPOINT_REPLAY_ARGUMENTS");
    let mut options = BTreeMap::new();
    for pair in args.chunks(2) {
        let [name, value] = pair else {
            return Err(invalid());
        };
        if !matches!(
            name.as_str(),
            "--checkpoint-manifest"
                | "--checkpoint-manifest-sha256"
                | "--checkpoint-payload"
                | "--checkpoint-payload-sha256"
                | "--checkpoint-journal-unit"
                | "--checkpoint-journal-unit-sha256"
                | "--checkpoint-pool-state-out"
        ) || value.is_empty()
            || options.insert(name.as_str(), value.as_str()).is_some()
        {
            return Err(invalid());
        }
    }
    let required = |name: &str| options.get(name).copied().ok_or_else(invalid);
    let journal = match (
        options.get("--checkpoint-journal-unit").copied(),
        options.get("--checkpoint-journal-unit-sha256").copied(),
    ) {
        (Some(path), Some(digest)) => Some((Path::new(path), digest)),
        (None, None) => None,
        _ => return Err(invalid()),
    };
    let report = xone_quote_api::checkpoint_replay::verify_with_pool_state(
        Path::new(required("--checkpoint-manifest")?),
        required("--checkpoint-manifest-sha256")?,
        Path::new(required("--checkpoint-payload")?),
        required("--checkpoint-payload-sha256")?,
        journal,
        options
            .get("--checkpoint-pool-state-out")
            .copied()
            .map(Path::new),
    )?;
    std::io::stdout()
        .lock()
        .write_all(&report)
        .map_err(|_| err("ROUTER_CHECKPOINT_REPLAY_REPORT_WRITE"))
}
