#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        eprintln!(
            "{}",
            serde_json::json!({"timestamp_ms":xone_observability::now_ms(),"service":"chain-parser-rust","role":"startup","level":"error","event":"service_start_failed","config_release":"unavailable","config_public_hash":"","fields":{"error_code":e.0}})
        );
        std::process::exit(1);
    }
}
async fn run() -> xone_domain::Result<()> {
    let (path, check) = xone_config::cli_args()?;
    let config = xone_config::load(path, "chain-parser-rust")?;
    config.validate_workload_chain()?;
    if config.config.control.backend == "postgres" {
        let secret = config.control_secret_path();
        let directory = secret.parent().ok_or_else(|| xone_domain::err("CONFIG_PATH"))?;
        xone_control::validate_dsn(
            &config.control_dsn,
            config.config.control.allow_plaintext_development,
            directory,
        )?;
    }
    if check {
        println!(
            "{}",
            serde_json::json!({"service":"chain-parser-rust","valid":true,"public_hash":config.public_hash,"economic_hash":config.economic_hash})
        );
        return Ok(());
    }
    xone_solana_ingest::service::run(config).await
}
