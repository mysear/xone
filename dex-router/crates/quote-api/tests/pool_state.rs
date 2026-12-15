use reqwest::{Client, StatusCode};
use serde_json::{json, Value};
use xone_domain::{hash, Amount, Record, Snapshot};
use xone_quote_api::Api;

const EVM: &str = "evm:31337";
const SECOND: &str = "evm:31338";
const TOKEN: &str = "pool-state-local-http-test";

fn baseline() -> Snapshot {
    serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap()
}

fn record(next: &Snapshot, kind: &str) -> Record {
    Record {
        reference: next.reference.clone(),
        kind: kind.into(),
        record_id: hash(&next.reference).unwrap(),
        payload_hash: hash(&next.pools).unwrap(),
        pools: next.pools.clone(),
        normalized_facts: None,
    }
}

// Use an actual loopback connection so request decoding and HTTP error responses
// are checked alongside the replica transitions.
struct Server {
    api: Api,
    client: Client,
    url: String,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    async fn start() -> Self {
        Self::configured(|_| {}).await
    }

    async fn configured(configure: impl FnOnce(&mut xone_config::ConfigSnapshot)) -> Self {
        let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
        cfg.token = TOKEN.into();
        configure(&mut cfg);
        let mut second = cfg.config.chains[0].clone();
        second.key = SECOND.into();
        cfg.config.chains.push(second);
        let api = Api::new(cfg).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/pools/", listener.local_addr().unwrap());
        let app = api.handler();
        let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder()
            .no_proxy()
            .timeout(std::time::Duration::from_secs(10))
            .build()
            .unwrap();
        Self {
            api,
            client,
            url,
            task,
        }
    }

    async fn get(&self, suffix: &str, status: StatusCode) -> Value {
        let response = self
            .client
            .get(format!("{}{suffix}", self.url))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap();
        let actual = response.status();
        if actual.is_success() {
            assert_eq!(response.headers()["cache-control"], "private, no-store");
        }
        let body = response.text().await.unwrap();
        assert_eq!(actual, status, "{suffix}: {body}");
        if !actual.is_success() {
            assert!(!body.contains("reserve0") && !body.contains("snapshotRef"));
        }
        serde_json::from_str(&body).unwrap()
    }
}

#[tokio::test]
async fn pool_and_quote_share_quota_and_expose_retry_to_allowed_origin() {
    let origin = "https://quotes.example";
    let server = Server::configured(|cfg| {
        cfg.config.api.requests_per_minute = 1;
        cfg.config.api.cors_allowed_origins = vec![origin.into()];
    })
    .await;
    let initial = baseline();
    let path = format!("{}?chainKey={EVM}", initial.pools[0].pool_id);
    server.api.replica.install_baseline(initial).unwrap();
    let start = xone_observability::now_ms();
    server.get(&path, StatusCode::OK).await;
    let url = server.url.replace("/v1/pools/", "/v1/quote");
    let quote = || {
        server
            .client
            .post(&url)
            .bearer_auth(TOKEN)
            .header("origin", origin)
            .body("{}")
            .send()
    };
    let mut limited = quote().await.unwrap();
    if limited.status() == StatusCode::BAD_REQUEST {
        assert_ne!(start / 60_000, xone_observability::now_ms() / 60_000);
        limited = quote().await.unwrap();
    }
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    let headers = limited.headers();
    assert_eq!(headers["access-control-allow-origin"], origin);
    assert_eq!(
        headers["access-control-expose-headers"],
        "retry-after,x-request-id"
    );
    let request_id = headers["x-request-id"].to_str().unwrap();
    assert_eq!(request_id.len(), 32);
    assert!(request_id.bytes().all(|b| b.is_ascii_hexdigit()));
    let retry = headers["retry-after"].to_str().unwrap();
    assert!((1..=60).contains(&retry.parse::<u64>().unwrap()));
    let body: Value = serde_json::from_str(&limited.text().await.unwrap()).unwrap();
    assert_eq!(body, json!({"error":"RATE_LIMITED"}));
}

#[tokio::test]
async fn pool_lookup_is_authorized_and_never_guesses_between_chains() {
    let server = Server::start().await;
    let initial = baseline();
    let id = &initial.pools[0].pool_id;
    let response = server
        .client
        .get(format!("{}{id}", server.url))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let scoped = format!("{id}?chainKey={EVM}");
    server.get(&scoped, StatusCode::SERVICE_UNAVAILABLE).await;
    server
        .api
        .replica
        .install_baseline(initial.clone())
        .unwrap();
    let detail = server.get(id, StatusCode::OK).await;
    assert_eq!(detail["pool"], json!(initial.pools[0]));
    assert_eq!(detail["chainKey"], EVM);
    assert_eq!(detail["poolId"], *id);
    assert_eq!(detail["stateHash"], hash(&initial.pools[0]).unwrap());
    assert_eq!(detail["snapshotRef"], json!(initial.reference));
    assert_eq!(detail["available"], true);
    assert_eq!(detail["unavailableReason"], Value::Null);
    for (query, code) in [
        (format!("{id}?chainKey=evm:77"), "CHAIN_NOT_FOUND"),
        (
            format!("0x{}?chainKey={EVM}", "ab".repeat(20)),
            "POOL_NOT_FOUND",
        ),
    ] {
        assert_eq!(
            server.get(&query, StatusCode::NOT_FOUND).await["error"],
            code
        );
    }
    for q in ["viewId=", "chainKey=evm:31337&chainKey=evm:31338", "slot=1"] {
        server
            .get(&format!("{id}?{q}"), StatusCode::BAD_REQUEST)
            .await;
    }
    let mut other = initial.clone();
    other.reference.block.chain_key = SECOND.into();
    for pool in &mut other.pools {
        pool.chain_key = SECOND.into();
    }
    other.pools[0].reserve1 = Amount(42u64.into());
    server.api.replica.install_baseline(other.clone()).unwrap();
    assert_eq!(
        server.get(id, StatusCode::CONFLICT).await["error"],
        "POOL_ID_AMBIGUOUS"
    );
    assert_eq!(server.get(&scoped, StatusCode::OK).await, detail);
    let second = server
        .get(&format!("{id}?chainKey={SECOND}"), StatusCode::OK)
        .await;
    assert_eq!(second["pool"], json!(other.pools[0]));
    assert_ne!(second["stateHash"], detail["stateHash"]);
    server.api.replica.suspend(SECOND);
    assert_eq!(
        server.get(id, StatusCode::CONFLICT).await["error"],
        "POOL_ID_AMBIGUOUS"
    );
    assert_eq!(server.get(&scoped, StatusCode::OK).await, detail);
}

#[tokio::test]
async fn pool_lookup_tracks_commits_and_rejects_outdated_bindings() {
    let server = Server::start().await;
    let mut next = baseline();
    server.api.replica.install_baseline(next.clone()).unwrap();
    let path = format!("{}?chainKey={EVM}", next.pools[0].pool_id);
    let before = server.get(&path, StatusCode::OK).await;
    let old = before["viewId"].as_str().unwrap();
    let protocol = before["protocolViewId"].as_str().unwrap();
    let bound = format!("{path}&viewId={old}&protocolViewId={protocol}");
    assert_eq!(server.get(&bound, StatusCode::OK).await, before);
    next.reference.journal_seq += 1;
    next.reference.block.number_or_slot += 1;
    next.reference.block.parent_hash = next.reference.block.hash.clone();
    next.reference.block.hash = format!("0x{}", "cd".repeat(32));
    next.pools[0].reserve1 = Amount(2_000_000u64.into());
    server
        .api
        .replica
        .apply(record(&next, "BLOCK_COMMIT"))
        .unwrap();
    let after = server.get(&path, StatusCode::OK).await;
    assert_eq!(after["snapshotRef"], json!(next.reference));
    assert_eq!(after["pool"], json!(next.pools[0]));
    assert_eq!(after["stateHash"], hash(&next.pools[0]).unwrap());
    for field in ["viewId", "protocolViewId", "stateHash"] {
        assert_ne!(after[field], before[field]);
    }
    for query in [
        format!("{path}&viewId={old}"),
        format!("{path}&protocolViewId={protocol}"),
        bound,
    ] {
        assert_eq!(
            server.get(&query, StatusCode::CONFLICT).await["error"],
            "QUOTE_STATE_CHANGED"
        );
    }
    next.reference.canonical_epoch += 1;
    next.reference.journal_seq += 1;
    server
        .api
        .replica
        .apply(record(&next, "REORG_BEGIN"))
        .unwrap();
    server.get(&path, StatusCode::SERVICE_UNAVAILABLE).await;
    next.reference.journal_seq += 1;
    next.reference.block.hash = format!("0x{}", "ef".repeat(32));
    next.pools[0].reserve1 = Amount(3_000_000u64.into());
    server
        .api
        .replica
        .apply(record(&next, "REORG_COMMIT"))
        .unwrap();
    let replacement = server.get(&path, StatusCode::OK).await;
    assert_eq!(replacement["snapshotRef"], json!(next.reference));
    assert_eq!(replacement["pool"], json!(next.pools[0]));
    assert_ne!(replacement["stateHash"], after["stateHash"]);
}

#[tokio::test]
async fn stale_pool_cannot_be_retrieved_from_a_diagnostic_view() {
    let server = Server::start().await;
    let mut expired = baseline();
    expired.reference.block.timestamp_ms = 1;
    let path = format!("{}?chainKey={EVM}", expired.pools[0].pool_id);
    server.api.replica.install_baseline(expired).unwrap();
    assert_eq!(
        server.get(&path, StatusCode::SERVICE_UNAVAILABLE).await["error"],
        "STATE_TOO_OLD"
    );
}

#[tokio::test]
async fn solana_slot_and_excluded_evm_pool_report_only_their_own_committed_state() {
    let server = Server::start().await;
    let mut evm = baseline();
    evm.pools[0].reserve0 = Amount::zero();
    let sol: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/solana/baseline.json")).unwrap();
    for snapshot in [&evm, &sol] {
        server
            .api
            .replica
            .install_baseline(snapshot.clone())
            .unwrap();
        let pool = &snapshot.pools[0];
        let query = format!("{}?chainKey={}", pool.pool_id, pool.chain_key);
        let detail = server.get(&query, StatusCode::OK).await;
        assert_eq!(detail["snapshotRef"], json!(snapshot.reference));
        assert_eq!(detail["pool"], json!(pool));
        assert_eq!(detail["stateHash"], hash(pool).unwrap());
        if pool.chain_key == EVM {
            assert_eq!(detail["available"], false);
            assert_eq!(detail["unavailableReason"], "V2_NO_LIQUIDITY");
        } else {
            assert_eq!(detail["available"], true);
        }
    }
}
