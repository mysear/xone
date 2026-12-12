//! Loopback HTTP and the real worker for integration/tools/acceptance/arbitrum_v3.cjs.
#[path = "../src/local_simulation/arbitrum_fixture.rs"]
mod fixture;

#[tokio::main]
async fn main() {
    let arg = std::env::args().nth(1).expect("fixture directory");
    if arg == "--evm-simulation-worker" {
        if let Err(error) = xone_simulation::worker::run_stdio() {
            eprintln!("{}", error.0);
            std::process::exit(1);
        }
        return;
    }
    let dir = std::path::Path::new(&arg);
    let tier = std::env::args()
        .nth(2)
        .map(|t| t.parse().expect("single-pool fee tier"));
    let (config, snapshot) = fixture::load(dir, tier);
    let api = xone_quote_api::Api::new(config).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let listener = fixture::listen(dir).await;
    axum::serve(listener, api.handler()).await.unwrap();
}
