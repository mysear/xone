use super::*;
use base64::{engine::general_purpose::STANDARD, Engine};
use std::sync::atomic::{AtomicU64, AtomicU8};

#[path = "service_writer_recovery_tests.rs"]
mod writer_recovery;

#[path = "../tests/orca_support.rs"]
mod orca_support;

static NEXT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
struct Provider {
    first_pool: Option<String>, // Fault 6 omits this pool's data only.
    fault: Arc<AtomicU8>, // 0: normal, 1: offline, 2: wrong genesis, 3: paused, 4: forked head, 5: missing parent slot
    slot: Arc<AtomicU64>,
    head_slot: Arc<AtomicU64>,
    parent_hash_of_100: Arc<AtomicU8>,
    parent_of_103: Arc<AtomicU64>,
    genesis_calls: Arc<AtomicU64>,
    slot_calls: Arc<AtomicU64>,
    block_calls: Arc<AtomicU64>,
    genesis_delay_ms: Arc<AtomicU64>,
    head_barrier: Arc<tokio::sync::Barrier>,
    account_reads: Arc<AtomicU64>,
    unavailable_calls: Arc<AtomicU64>,
    resume: Arc<tokio::sync::Semaphore>,
    history_reads: Arc<AtomicU64>,
    history_resume: Arc<tokio::sync::Semaphore>,
    genesis: String,
    hash: String,
    timestamp: Arc<AtomicU64>,
    accounts: Arc<BTreeMap<String, Value>>,
}

fn later_block_hash(slot: u64) -> String {
    let mut bytes = [0; 32];
    bytes[..8].copy_from_slice(&slot.to_be_bytes());
    bs58::encode(bytes).into_string()
}

fn fixture_block(p: &Provider, q: &Value) -> Value {
    let height = q["params"][0].as_u64().unwrap();
    let (hash, parent, parent_slot) = match height {
        100 => (
            p.hash.clone(),
            orca_support::key(p.parent_hash_of_100.load(Ordering::Acquire)),
            99,
        ),
        101 => (orca_support::key(78), p.hash.clone(), 100),
        103 => {
            let parent_slot = p.parent_of_103.load(Ordering::Acquire);
            let parent = if p.fault.load(Ordering::Acquire) == 4 {
                orca_support::key(79)
            } else if parent_slot == 101 {
                orca_support::key(78)
            } else {
                p.hash.clone()
            };
            (orca_support::key(80), parent, parent_slot)
        }
        105 => (orca_support::key(81), orca_support::key(80), 103),
        106 => (later_block_hash(106), orca_support::key(81), 105),
        height if height > 106 => (
            later_block_hash(height),
            later_block_hash(height - 1),
            height - 1,
        ),
        _ => panic!("unknown fixture block {height}"),
    };
    let mut block = json!({"blockTime":p.timestamp.load(Ordering::Acquire),"blockhash":hash,"previousBlockhash":parent,"parentSlot":parent_slot});
    if height == 101 {
        match p.fault.load(Ordering::Acquire) {
            11 => block["previousBlockhash"] = json!(orca_support::key(83)),
            12 => block["blockTime"] = json!(p.timestamp.load(Ordering::Acquire) + 1),
            13 => block = Value::Null,
            14 => block["parentSlot"] = json!(99),
            _ => {}
        }
    }
    if height == 103 {
        match p.fault.load(Ordering::Acquire) {
            8 => block["blockhash"] = json!(p.hash),
            9 => block["blockhash"] = json!(parent),
            10 => block["previousBlockhash"] = json!(p.hash),
            _ => {}
        }
    }
    if height == 131 && p.fault.load(Ordering::Acquire) == 24 {
        block["previousBlockhash"] = json!(orca_support::key(84));
    }
    match q["params"][1]["transactionDetails"].as_str() {
        Some("full") => block["transactions"] = json!([]),
        Some("signatures") => block["signatures"] = json!([]),
        _ => {}
    }
    if p.fault.load(Ordering::Acquire) == 5 {
        block.as_object_mut().unwrap().remove("parentSlot");
    }
    block
}

async fn rpc_reply(State(p): State<Provider>, Json(q): Json<Value>) -> axum::response::Response {
    if p.fault.load(Ordering::Acquire) == 1 {
        p.unavailable_calls.fetch_add(1, Ordering::AcqRel);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"offline"})),
        )
            .into_response();
    }
    if let Some(batch) = q.as_array() {
        let fault = p.fault.load(Ordering::Acquire);
        match fault {
            20 => return StatusCode::PAYLOAD_TOO_LARGE.into_response(),
            21 => return StatusCode::TOO_MANY_REQUESTS.into_response(),
            22 => return StatusCode::SERVICE_UNAVAILABLE.into_response(),
            23 => return std::future::pending().await,
            _ => {}
        }
        if fault == 15 {
            return Json(json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600}})).into_response();
        }
        let mut rows = Vec::new();
        for req in batch.iter().rev() {
            let id = req["id"].as_u64().unwrap();
            assert_eq!(req["method"], "getBlock");
            assert_eq!(req["params"][0], id);
            assert_eq!(req["params"][1]["commitment"], "confirmed");
            if matches!(id, 102 | 104) {
                rows.push(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32007}}));
            } else {
                rows.push(json!({"jsonrpc":"2.0","id":id,"result":fixture_block(&p, req)}));
            }
        }
        match fault {
            16 => rows[0]["id"] = rows[1]["id"].clone(),
            17 => rows[0]["id"] = json!(9999),
            18 => { rows.pop(); }
            19 => rows[0]["result"] = rows[1]["result"].clone(),
            _ => {}
        }
        return Json(rows).into_response();
    }
    let method = q["method"].as_str().unwrap();
    if method == "getSlot" {
        p.slot_calls.fetch_add(1, Ordering::AcqRel);
    }
    if p.fault.load(Ordering::Acquire) == 26
        && matches!(method, "getGenesisHash" | "getSlot")
    {
        p.head_barrier.wait().await;
    }
    if matches!(p.fault.load(Ordering::Acquire), 29 | 31) && method == "getSlot" {
        std::future::pending::<()>().await;
    }
    if matches!(p.fault.load(Ordering::Acquire), 27 | 28 | 30) && method == "getSlot" {
        p.unavailable_calls.fetch_add(1, Ordering::AcqRel);
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"error":"slot unavailable"})),
        )
            .into_response();
    }
    if method == "getBlock" && p.fault.load(Ordering::Acquire) == 25 {
        let slot = q["params"][0].as_u64().unwrap();
        if !matches!(slot, 132 | 131 | 101 | 100) {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    }
    if method == "getGenesisHash" {
        p.genesis_calls.fetch_add(1, Ordering::AcqRel);
        if p.fault.load(Ordering::Acquire) == 3 {
            p.resume.acquire().await.unwrap().forget();
        }
        let delay = p.genesis_delay_ms.load(Ordering::Acquire);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
    let slot = p.slot.load(Ordering::Acquire);
    let result = match method {
        "getGenesisHash" if matches!(p.fault.load(Ordering::Acquire), 2 | 28 | 30 | 31) => {
            json!("wrong-genesis")
        }
        "getGenesisHash" => json!(p.genesis),
        "getSlot" => match q["params"][0]["commitment"].as_str() {
            Some("confirmed") => json!(p.head_slot.load(Ordering::Acquire)),
            Some("finalized") => json!(slot),
            _ => panic!("unexpected slot commitment: {q}"),
        },
        "getBlocks" => {
            p.history_reads.fetch_add(1, Ordering::AcqRel);
            p.history_resume.acquire().await.unwrap().forget();
            let from = q["params"][0].as_u64().unwrap();
            let to = q["params"][1].as_u64().unwrap();
            json!([100, 103, 105]
                .into_iter()
                .filter(|s| (from..=to).contains(s))
                .collect::<Vec<_>>())
        }
        "getMultipleAccounts" => {
            p.account_reads.fetch_add(1, Ordering::AcqRel);
            let accounts = q["params"][0]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| {
                    let key = id.as_str().unwrap();
                    if p.fault.load(Ordering::Acquire) == 6 && p.first_pool.as_deref() == Some(key) {
                        return Value::Null;
                    }
                    let mut value = p.accounts.get(key).cloned().unwrap_or(Value::Null);
                    if key == orca_support::CLOCK {
                        let mut clock =
                            STANDARD.decode(value["data"][0].as_str().unwrap()).unwrap();
                        let clock_slot = if p.fault.load(Ordering::Acquire) == 7 {
                            slot + 1
                        } else {
                            slot
                        };
                        orca_support::put64(&mut clock, 0, clock_slot);
                        orca_support::put64(&mut clock, 32, p.timestamp.load(Ordering::Acquire));
                        value["data"][0] = json!(STANDARD.encode(clock));
                    }
                    value
                })
                .collect::<Vec<_>>();
            json!({"context":{"slot":slot},"value":accounts})
        }
        "getBlock" => {
            p.block_calls.fetch_add(1, Ordering::AcqRel);
            fixture_block(&p, &q)
        }
        _ => panic!("unexpected RPC method: {q}"),
    };
    Json(json!({"jsonrpc":"2.0","id":1,"result":result})).into_response()
}

async fn provider(
    label: &str,
    fault: u8,
    hash: u8,
) -> (Chain, Provider, tokio::task::JoinHandle<()>) {
    // Exact synthetic account bytes pass the normal Orca/RPC decoders. This is
    // an isolation regression, not a claim about an independent mainnet bank.
    let mut fixture = orca_support::Fixture::new(false);
    let timestamp = now_ms() / 1000;
    orca_support::put64(
        &mut fixture.accounts.get_mut(orca_support::CLOCK).unwrap().data,
        32,
        timestamp,
    );
    let accounts = fixture
        .accounts
        .iter()
        .map(|(id, a)| {
            (
                id.clone(),
                json!({"owner":a.owner,"data":[STANDARD.encode(&a.data),"base64"],
            "executable":a.executable,"lamports":a.lamports}),
            )
        })
        .collect();
    let mut chain = fixture.chain;
    chain.pools = vec![fixture.pool];
    serve_provider(label, fault, hash, timestamp, chain, accounts).await
}

async fn serve_provider(
    label: &str,
    fault: u8,
    hash: u8,
    timestamp: u64,
    mut chain: Chain,
    accounts: BTreeMap<String, Value>,
) -> (Chain, Provider, tokio::task::JoinHandle<()>) {
    let state = Provider {
        first_pool: chain.pools.first().map(|pool| pool.id.clone()),
        fault: Arc::new(AtomicU8::new(fault)),
        slot: Arc::new(AtomicU64::new(100)),
        head_slot: Arc::new(AtomicU64::new(100)),
        parent_hash_of_100: Arc::new(AtomicU8::new(71)),
        parent_of_103: Arc::new(AtomicU64::new(100)),
        genesis_calls: Arc::new(AtomicU64::new(0)),
        slot_calls: Arc::new(AtomicU64::new(0)),
        block_calls: Arc::new(AtomicU64::new(0)),
        genesis_delay_ms: Arc::new(AtomicU64::new(0)),
        head_barrier: Arc::new(tokio::sync::Barrier::new(2)),
        account_reads: Arc::new(AtomicU64::new(0)),
        unavailable_calls: Arc::new(AtomicU64::new(0)),
        resume: Arc::new(tokio::sync::Semaphore::new(0)),
        history_reads: Arc::new(AtomicU64::new(0)),
        history_resume: Arc::new(tokio::sync::Semaphore::new(0)),
        genesis: format!("genesis-{label}"),
        hash: orca_support::key(hash),
        timestamp: Arc::new(AtomicU64::new(timestamp)),
        accounts: Arc::new(accounts),
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/", post(rpc_reply))
        .with_state(state.clone());
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    chain.key = format!("solana:startup-{label}");
    chain.owner_service = "chain-parser-rust".into();
    chain.genesis_hash = state.genesis.clone();
    chain.rpc_urls = vec![format!("http://{address}/")];
    (chain, state, task)
}

fn configuration(chains: Vec<Chain>) -> (ConfigSnapshot, std::path::PathBuf) {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let path = std::env::temp_dir().join(format!(
        "xone-round243-state-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    cfg.config.state.path = path.to_string_lossy().into();
    cfg.config.history.enabled = false;
    cfg.config.chains = chains;
    (cfg, path)
}

async fn chain_status(parser: &Parser, key: &str) -> StatusCode {
    status(State(parser.clone()), HeaderMap::new(), Path(key.into()))
        .await
        .into_response()
        .status()
}

#[tokio::test]
async fn quote_head_checks_owner_bank_across_skipped_slots() {
    let (chain, rpc, task) = provider("quote-head", 0, 70).await;
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.token = "quote-head-fixture".into();
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    rpc.head_slot.store(103, Ordering::Release);

    let get_head = |headers| quote_head(State(parser.clone()), headers, Path(chain.key.clone()));
    assert_eq!(
        get_head(HeaderMap::new()).await.unwrap_err().0,
        StatusCode::UNAUTHORIZED
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        "authorization",
        "Bearer quote-head-fixture".parse().unwrap(),
    );
    let Json(observation) = get_head(headers.clone()).await.unwrap();
    let reference = parser.current(&chain.key).unwrap().reference;
    assert_eq!(observation["snapshotRef"], json!(reference));
    assert_eq!(observation["observedHead"]["number_or_slot"], 103);
    assert_eq!(
        observation["observedHead"]["parent_hash"],
        reference.block.hash
    );

    rpc.parent_of_103.store(101, Ordering::Release);
    let Json(observation) = get_head(headers.clone()).await.unwrap();
    assert_eq!(
        observation["observedHead"]["parent_hash"],
        orca_support::key(78)
    );
    for fault in [8, 9, 10, 11, 12, 13, 14] {
        rpc.fault.store(fault, Ordering::Release);
        assert_eq!(
            get_head(headers.clone()).await.unwrap_err().1 .0["error"],
            "QUOTE_HEAD_UNAVAILABLE"
        );
    }
    rpc.parent_of_103.store(100, Ordering::Release);
    rpc.fault.store(4, Ordering::Release);
    assert_eq!(
        get_head(headers.clone()).await.unwrap_err().1 .0["error"],
        "QUOTE_HEAD_UNAVAILABLE"
    );
    rpc.fault.store(2, Ordering::Release);
    assert_eq!(
        get_head(headers).await.unwrap_err().1 .0["error"],
        "QUOTE_HEAD_UNAVAILABLE"
    );
    parser.close().await;
    drop(parser);
    task.abort();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn quote_head_counts_links_and_restarts_failed_walk_on_peer() {
    let (mut chain, first, task) = provider("walk", 0, 70).await;
    let (backup, second, peer) = provider("walk", 0, 70).await;
    let timestamp = first.timestamp.load(Ordering::Acquire);
    second.timestamp.store(timestamp, Ordering::Release);
    let rpc = crate::rpc::Rpc {
        http: crate::rpc::build_client(Duration::from_secs(5)).unwrap(),
        max_bytes: 1 << 20,
    };
    let bank = xone_domain::BlockRef {
        chain_key: chain.key.clone(),
        number_or_slot: 100,
        hash: first.hash.clone(),
        parent_hash: orca_support::key(71),
        timestamp_ms: timestamp * 1000,
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(5);
    // 167 -> ... -> 106 -> 105 -> 103 -> 100 is 64 links.
    first.head_slot.store(167, Ordering::Release);
    let head = rpc.quote_head(&chain, &bank, 30_000, deadline()).await.unwrap();
    assert_eq!(head.number_or_slot, 167);
    first.head_slot.store(168, Ordering::Release);
    assert!(rpc.quote_head(&chain, &bank, 30_000, deadline()).await.is_err());
    first.head_slot.store(132, Ordering::Release);
    first.parent_of_103.store(101, Ordering::Release);
    for fault in [0, 15, 20] {
        first.fault.store(fault, Ordering::Release);
        let head = rpc.quote_head(&chain, &bank, 30_000, deadline()).await.unwrap();
        assert_eq!(head.number_or_slot, 132);
    }
    for fault in [11, 12, 13, 14, 16, 17, 18, 19] {
        first.fault.store(fault, Ordering::Release);
        assert!(rpc.quote_head(&chain, &bank, 30_000, deadline()).await.is_err(), "fault {fault}");
    }
    let limited = Rpc { max_bytes: 1024, ..rpc.clone() };
    first.fault.store(0, Ordering::Release);
    assert!(limited.quote_head(&chain, &bank, 30_000, deadline()).await.is_err());
    first.head_slot.store(103, Ordering::Release);
    first.parent_of_103.store(101, Ordering::Release);
    first.fault.store(11, Ordering::Release);
    second.head_slot.store(105, Ordering::Release);
    chain.rpc_urls.extend(backup.rpc_urls);
    let head = rpc.quote_head(&chain, &bank, 30_000, deadline()).await.unwrap();
    assert_eq!(head.number_or_slot, 105);
    // The primary still serves single requests for the entire path to 132.
    // Only a full restart on the backup can return its distinct tip at 105.
    first.head_slot.store(132, Ordering::Release);
    for fault in [21, 22, 23] {
        first.fault.store(fault, Ordering::Release);
        let end = tokio::time::Instant::now() + Duration::from_secs(2);
        let head = rpc.quote_head(&chain, &bank, 30_000, end).await.unwrap();
        assert_eq!(head.number_or_slot, 105, "fault {fault}");
    }
    task.abort();
    peer.abort();
}

#[tokio::test]
async fn quote_head_path_reuses_only_verified_interior_on_the_same_rpc() {
    let (chain, first, task) = provider("path", 0, 70).await;
    let (backup, second, peer) = provider("path", 16, 70).await;
    let timestamp = first.timestamp.load(Ordering::Acquire);
    second.timestamp.store(timestamp, Ordering::Release);
    for source in [&first, &second] {
        source.head_slot.store(132, Ordering::Release);
        source.parent_of_103.store(101, Ordering::Release);
    }
    let rpc = Rpc {
        http: crate::rpc::build_client(Duration::from_secs(5)).unwrap(),
        max_bytes: 1 << 20,
    };
    let bank = xone_domain::BlockRef {
        chain_key: chain.key.clone(),
        number_or_slot: 100,
        hash: first.hash.clone(),
        parent_hash: orca_support::key(71),
        timestamp_ms: timestamp * 1000,
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_secs(5);
    first.head_slot.store(100, Ordering::Release);
    let (_, same) = rpc.quote_head_path(&chain, &bank, 30_000, deadline(), None).await.unwrap();
    first.head_slot.store(132, Ordering::Release);
    // Single requests for interior slots fail. A Bank-only path must
    // still allow a batch when the confirmed head jumps far ahead.
    first.fault.store(25, Ordering::Release);
    let (head, path) = rpc.quote_head_path(&chain, &bank, 30_000, deadline(), Some(&same)).await.unwrap();
    // Even with an unusable batch endpoint, the four fresh boundary
    // reads suffice. The same apparent Bank on another URL cannot reuse it.
    let bounded = Rpc { max_bytes: 1024, ..rpc.clone() };
    let (reused, _) = bounded.quote_head_path(&chain, &bank, 30_000, deadline(), Some(&path)).await.unwrap();
    assert_eq!(head, reused);
    assert!(rpc.quote_head_path(&backup, &bank, 30_000, deadline(), Some(&path)).await.is_err());
    // A changed edge below the tip, and a fork at the Bank's direct
    // child, must both be checked even though the heights are unchanged.
    for fault in [24, 11, 13] {
        first.fault.store(fault, Ordering::Release);
        assert!(rpc.quote_head_path(&chain, &bank, 30_000, deadline(), Some(&path)).await.is_err());
    }
    first.fault.store(0, Ordering::Release);
    first.parent_hash_of_100.store(82, Ordering::Release);
    assert!(rpc.quote_head_path(&chain, &bank, 30_000, deadline(), Some(&path)).await.is_err());
    task.abort();
    peer.abort();
}

#[tokio::test]
async fn quote_head_admission_reads_are_parallel_and_gate_the_block_read() {
    let (chain, primary, task) = provider("quote-head-parallel", 26, 70).await;
    let timestamp = primary.timestamp.load(Ordering::Acquire);
    let rpc = crate::rpc::Rpc {
        http: crate::rpc::build_client(Duration::from_secs(5)).unwrap(),
        max_bytes: 1 << 20,
    };
    let bank = xone_domain::BlockRef {
        chain_key: chain.key.clone(),
        number_or_slot: 100,
        hash: primary.hash.clone(),
        parent_hash: orca_support::key(71),
        timestamp_ms: timestamp * 1000,
    };
    let deadline = || tokio::time::Instant::now() + Duration::from_millis(300);
    let head = rpc.quote_head(&chain, &bank, 30_000, deadline()).await.unwrap();
    assert_eq!(head.number_or_slot, 100);
    assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 1);
    assert_eq!(primary.slot_calls.load(Ordering::Acquire), 1);
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);

    primary.fault.store(2, Ordering::Release);
    assert!(rpc.quote_head(&chain, &bank, 30_000, deadline()).await.is_err());
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);

    primary.fault.store(28, Ordering::Release);
    let error = rpc
        .quote_head_at(&chain.rpc_urls[0], &chain, &bank, 30_000, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0, "RPC_GENESIS_MISMATCH");
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);

    primary.fault.store(0, Ordering::Release);
    primary.head_slot.store(99, Ordering::Release);
    let error = rpc
        .quote_head_at(&chain.rpc_urls[0], &chain, &bank, 30_000, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0, "QUOTE_HEAD_BANK_MISMATCH");
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);

    primary.head_slot.store(100, Ordering::Release);
    primary.fault.store(27, Ordering::Release);
    let error = rpc
        .quote_head_at(&chain.rpc_urls[0], &chain, &bank, 30_000, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0, "RPC_HTTP_STATUS");
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);

    primary.genesis_delay_ms.store(20, Ordering::Release);
    primary.fault.store(30, Ordering::Release);
    let error = rpc
        .quote_head_at(&chain.rpc_urls[0], &chain, &bank, 30_000, None)
        .await
        .err()
        .unwrap();
    assert_eq!(error.0, "RPC_GENESIS_MISMATCH");

    primary.fault.store(3, Ordering::Release);
    let timed_out = rpc
        .quote_head(
            &chain,
            &bank,
            30_000,
            tokio::time::Instant::now() + Duration::from_millis(30),
        )
        .await;
    assert!(timed_out.is_err());
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 1);
    task.abort();
}

#[tokio::test]
async fn quote_head_switches_source_after_genesis_mismatch_without_cross_source_reads() {
    let (mut chain, primary, task) = provider("quote-head-fallback", 31, 70).await;
    let (backup, secondary, peer) = provider("quote-head-fallback", 0, 70).await;
    chain.rpc_urls.extend(backup.rpc_urls);
    let timestamp = primary.timestamp.load(Ordering::Acquire);
    secondary.timestamp.store(timestamp, Ordering::Release);
    let rpc = crate::rpc::Rpc {
        http: crate::rpc::build_client(Duration::from_secs(5)).unwrap(),
        max_bytes: 1 << 20,
    };
    let bank = xone_domain::BlockRef {
        chain_key: chain.key.clone(),
        number_or_slot: 100,
        hash: primary.hash.clone(),
        parent_hash: orca_support::key(71),
        timestamp_ms: timestamp * 1000,
    };
    let started = tokio::time::Instant::now();
    let head = rpc
        .quote_head(
            &chain,
            &bank,
            30_000,
            tokio::time::Instant::now() + Duration::from_secs(2),
        )
        .await
        .unwrap();
    assert_eq!(head.number_or_slot, 100);
    assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 1);
    assert_eq!(primary.slot_calls.load(Ordering::Acquire), 1);
    assert_eq!(primary.block_calls.load(Ordering::Acquire), 0);
    assert_eq!(secondary.genesis_calls.load(Ordering::Acquire), 1);
    assert_eq!(secondary.slot_calls.load(Ordering::Acquire), 1);
    assert_eq!(secondary.block_calls.load(Ordering::Acquire), 1);
    assert!(started.elapsed() < Duration::from_millis(200));
    task.abort();
    peer.abort();
}

async fn wait_until(check: impl Fn() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !check() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("chain condition timed out");
}

#[tokio::test]
async fn rust_slow_rpc_allows_peer_start_and_commit_and_bounds_pending_work() {
    for slow_first in [true, false] {
        let (a, slow, a_task) = provider("paused", 3, 70).await;
        let (b, fast, b_task) = provider("fast", 0, 72).await;
        let chains = if slow_first {
            vec![a.clone(), b.clone()]
        } else {
            vec![b.clone(), a.clone()]
        };
        let (mut cfg, path) = configuration(chains);
        cfg.config.journal.request_timeout_ms = 30_000;
        let parser = Parser::new(cfg).unwrap();
        tokio::time::timeout(Duration::from_secs(5), parser.start())
            .await
            .unwrap()
            .unwrap();
        wait_until(|| slow.genesis_calls.load(Ordering::Acquire) == 1).await;
        assert_eq!(
            chain_status(&parser, &a.key).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let busy_writer = parser.writers[&a.key].lock().await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), ready(State(parser.clone())))
                .await
                .unwrap()
                .into_response()
                .status(),
            StatusCode::OK
        );
        drop(busy_writer);
        let before = parser.current(&b.key).unwrap();
        fast.slot.store(101, Ordering::Release);
        for _ in 0..128 {
            parser.schedule_tick();
        }
        wait_until(|| {
            parser
                .current(&b.key)
                .is_ok_and(|s| s.reference.block.number_or_slot == 101)
        })
        .await;
        let after = parser.current(&b.key).unwrap();
        assert_eq!(
            after.reference.block.parent_hash,
            before.reference.block.hash
        );
        assert_eq!(
            after.reference.journal_seq,
            before.reference.journal_seq + 1
        );
        assert_eq!(chain_status(&parser, &b.key).await, StatusCode::OK);
        if slow_first {
            // Let startup and the single queued tick finish after the peer
            // advances. Both use the same bank, so only one baseline exists.
            slow.resume.add_permits(2);
            wait_until(|| slow.genesis_calls.load(Ordering::Acquire) == 2).await;
            let _settled = parser.chain_actors[&a.key].lock().await;
            assert_eq!(parser.current(&a.key).unwrap().reference.journal_seq, 1);
            assert_eq!(slow.genesis_calls.load(Ordering::Acquire), 2);
        }
        tokio::time::timeout(Duration::from_secs(2), parser.close())
            .await
            .unwrap();
        slow.resume.add_permits(1);
        assert!(parser.workers.lock().unwrap().is_empty());
        assert!(parser.stream_tasks.lock().await.is_empty());
        assert!(parser.current(&b.key).is_err());
        if !slow_first {
            assert!(parser.stores[&a.key].lock().unwrap().previous().is_none());
        }
        a_task.abort();
        b_task.abort();
        let _ = a_task.await;
        let _ = b_task.await;
        drop(parser);
        std::fs::remove_dir_all(path).unwrap();
    }
}

// Only inspect the evidence after a failure. Reading WAL status on the hot
// path would compete with the very writes these wall-clock tests measure.
fn budget_failure(
    parser: &Parser,
    chain: &Chain,
    provider: &Provider,
    started: std::time::Instant,
) -> String {
    let elapsed = started.elapsed();
    let pending = parser
        .pending_starts
        .lock()
        .unwrap()
        .get(&chain.key)
        .cloned();
    let wal = parser.source_wals[&chain.key].status();
    let selection = parser
        .baseline_selections
        .get(&chain.key)
        .map(|s| s.status());
    format!(
        "chain={} elapsed={elapsed:?} budget_ms={:?} pending={pending:?} genesis_calls={} account_reads={} wal={wal:?} selection={selection:?}",
        chain.key,
        chain.baseline_attempt_budget_ms,
        provider.genesis_calls.load(Ordering::Acquire),
        provider.account_reads.load(Ordering::Acquire),
    )
}

#[tokio::test]
async fn baseline_attempt_budget_is_per_chain_and_renews_on_retry() {
    let (mut slow, paused, slow_task) = provider("budget-slow", 3, 70).await;
    let (peer, _, peer_task) = provider("budget-peer", 0, 72).await;
    slow.baseline_attempt_budget_ms = Some(3_000);
    let (mut cfg, path) = configuration(vec![slow.clone(), peer.clone()]);
    cfg.config.journal.request_timeout_ms = 10_000;
    let parser = Parser::new(cfg).unwrap();
    let startup_started = std::time::Instant::now();
    parser.start().await.unwrap();
    // Startup returns on the first healthy chain. The slower worker records
    // its own timeout independently, before it can be retried by tick.
    let before = parser.current(&peer.key).unwrap();
    wait_until(|| parser.pending_start(&slow.key)).await;
    assert_eq!(
        parser.pending_starts.lock().unwrap()[&slow.key],
        "BASELINE_ATTEMPT_BUDGET_EXCEEDED"
    );
    assert!(
        startup_started.elapsed()
            >= Duration::from_millis(slow.baseline_attempt_budget_ms.unwrap(),)
    );
    assert!(paused.genesis_calls.load(Ordering::Acquire) > 0);
    assert!(parser.current(&slow.key).is_err());
    assert!(parser.stores[&slow.key]
        .lock()
        .unwrap()
        .journal(0, 10)
        .unwrap()
        .is_empty());
    paused.fault.store(0, Ordering::Release);
    paused.resume.add_permits(1);
    let started = std::time::Instant::now();
    parser.tick().await;
    assert_eq!(parser.current(&peer.key).unwrap(), before);
    let recovered = parser.current(&slow.key).unwrap_or_else(|e| {
        panic!(
            "retry failed: {e:?} {}",
            budget_failure(&parser, &slow, &paused, started)
        )
    });
    assert_eq!(recovered.reference.online_generation, 1);
    assert!(!parser.pending_start(&slow.key));
    parser.close().await;
    slow_task.abort();
    peer_task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn baseline_attempt_budget_rejects_late_success_before_commit() {
    let mut chain = xone_config::load("../../config/config-test.yaml", "chain-parser-rust")
        .unwrap()
        .config
        .chains
        .remove(0);
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.config.chains[0].baseline_attempt_budget_ms = Some(1);
    let source = Arc::new(|_: &Chain| {
        std::thread::sleep(Duration::from_millis(10));
        Ok(crate::owner_baseline::snapshot(now_ms()))
    });
    let parser = Parser::with_source(cfg, Some(source)).unwrap();
    assert_eq!(
        parser.start().await.unwrap_err().0,
        "BASELINE_ATTEMPT_BUDGET_EXCEEDED"
    );
    for requested in [None, Some(60_000)] {
        chain.baseline_attempt_budget_ms = requested;
        assert_eq!(
            parser.reanchor(&chain, false).await.unwrap_err().0,
            "BASELINE_ATTEMPT_BUDGET_EXCEEDED"
        );
    }
    for invalid in [0, u64::MAX] {
        chain.baseline_attempt_budget_ms = Some(invalid);
        assert_eq!(
            parser.reanchor(&chain, false).await.unwrap_err().0,
            "CHAIN_BASELINE_ATTEMPT_BUDGET_INVALID"
        );
    }
    assert!(parser.current(&chain.key).is_err());
    assert!(parser.stores[&chain.key]
        .lock()
        .unwrap()
        .journal(0, 10)
        .unwrap()
        .is_empty());
    parser.close().await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn baseline_attempt_budget_reanchor_accepts_a_shorter_deadline() {
    let (mut chain, _, task) = provider("budget-request", 3, 70).await;
    chain.baseline_attempt_budget_ms = Some(10_000);
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.config.journal.request_timeout_ms = 5_000;
    let parser = Parser::new(cfg).unwrap();
    chain.baseline_attempt_budget_ms = Some(100);
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "BASELINE_ATTEMPT_BUDGET_EXCEEDED"
    );
    assert!(parser.current(&chain.key).is_err());
    parser.close().await;
    task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn baseline_attempt_budget_never_extends_rpc_and_survives_takeover() {
    for configured in [None, Some(5_000)] {
        let budget = BaselineDeadline::new(100, configured);
        assert_eq!(budget.rpc_deadline(), budget.rpc);
        assert_eq!(budget.rpc_timeout().0, "BASELINE_DEADLINE");
    }
    let initial = BaselineDeadline::new(5_000, Some(100));
    let second = BaselineDeadline {
        rpc: initial.rpc + Duration::from_secs(2),
        ..initial
    };
    assert_eq!(second.rpc_deadline(), initial.rpc_deadline());
    assert_eq!(second.rpc_timeout().0, "BASELINE_ATTEMPT_BUDGET_EXCEEDED");
}

#[tokio::test]
async fn rust_partial_startup_isolates_rpc_failure_in_both_orders_and_tick_recovers() {
    for fault in [1, 2] {
        for failed_first in [true, false] {
            let (a, failed, a_task) = provider("a", fault, 70).await;
            let (b, healthy, b_task) = provider("b", 0, 72).await;
            let chains = if failed_first {
                vec![a.clone(), b.clone()]
            } else {
                vec![b.clone(), a.clone()]
            };
            let (cfg, path) = configuration(chains);
            let parser = Parser::new(cfg).unwrap();
            parser.start().await.unwrap();
            assert_eq!(
                chain_status(&parser, &a.key).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(chain_status(&parser, &b.key).await, StatusCode::OK);
            assert_eq!(
                startup(State(parser.clone()))
                    .await
                    .into_response()
                    .status(),
                StatusCode::OK
            );
            assert_eq!(
                ready(State(parser.clone())).await.into_response().status(),
                StatusCode::OK
            );
            assert!(parser.stores[&a.key]
                .lock()
                .unwrap()
                .journal(0, 10)
                .unwrap()
                .is_empty());
            let before = parser.current(&b.key).unwrap();
            assert_eq!(before.reference.block.hash, healthy.hash);
            parser.tick().await;
            assert_eq!(
                chain_status(&parser, &a.key).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
            assert_eq!(parser.current(&b.key).unwrap(), before);
            failed.fault.store(0, Ordering::Release);
            parser.tick().await;
            let recovered = parser.current(&a.key).unwrap();
            assert_eq!(recovered.reference.block.hash, failed.hash);
            assert_eq!(recovered.reference.block.chain_key, a.key);
            assert_eq!(recovered.reference.block.number_or_slot, 100);
            assert_eq!(recovered.pools.len(), 1);
            assert_eq!(recovered.reference.online_generation, 1);
            assert!(!parser.pending_start(&a.key));
            assert_eq!(chain_status(&parser, &a.key).await, StatusCode::OK);
            assert_eq!(
                parser.current(&b.key).unwrap(),
                before,
                "peer recovery changed healthy chain versions/state"
            );
            parser.close().await;
            a_task.abort();
            b_task.abort();
            let _ = a_task.await;
            let _ = b_task.await;
            drop(parser);
            std::fs::remove_dir_all(path).unwrap();
        }
    }
}

#[tokio::test]
async fn baseline_last_failure_distinguishes_shared_clock_and_exclusive_pool() {
    let mut a = orca_support::Fixture::new(false);
    let mut b = orca_support::Fixture::with_pair(false, orca_support::key(7), orca_support::key(8));
    // The two fixtures share program/configuration/clock but own distinct
    // pool, mint, vault and tick-array accounts.
    for (index, offset) in [(1, 133), (2, 213)] {
        let vault = orca_support::key(20 + index as u8);
        let original = std::mem::replace(&mut b.pool.accounts[index], vault.clone());
        let balance = b.accounts.remove(&original).unwrap();
        b.accounts.insert(vault.clone(), balance);
        orca_support::put_key(
            &mut b.accounts.get_mut(&b.pool.id).unwrap().data,
            offset,
            &vault,
        );
    }
    a.chain.pools = vec![a.pool, b.pool];
    a.accounts.extend(b.accounts);
    let accounts = a
        .accounts
        .into_iter()
        .map(|(id, account)| {
            (
                id,
                json!({"owner":account.owner,"data":[STANDARD.encode(account.data),"base64"],
            "executable":account.executable,"lamports":account.lamports}),
            )
        })
        .collect();
    let (chain, node, task) =
        serve_provider("joint", 0, 70, now_ms() / 1000, a.chain, accounts).await;
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.token = "shared-test".into();
    cfg.config.journal.request_timeout_ms = 10_000;
    let parser = Parser::new(cfg).unwrap();
    let ready = || async {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer shared-test".parse().unwrap());
        let Json(report) = status(State(parser.clone()), headers, Path(chain.key.clone()))
            .await
            .unwrap();
        assert_eq!(report["ready"], true);
        report
    };
    parser.start().await.unwrap();
    let original = parser.current(&chain.key).unwrap();
    assert_eq!(original.pools.len(), 2);
    node.fault.store(7, Ordering::Release);
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "CLOCK_CONTEXT_MISMATCH"
    );
    assert_eq!(
        ready().await["baseline_last_failure"],
        json!({"error_code":"CLOCK_CONTEXT_MISMATCH"})
    );
    assert_eq!(parser.current(&chain.key).unwrap(), original);
    node.fault.store(0, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    assert!(ready().await.get("baseline_last_failure").is_none());
    assert_eq!(parser.current(&chain.key).unwrap(), original);

    node.fault.store(6, Ordering::Release);
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "ACCOUNT_MISSING"
    );
    assert_eq!(
        ready().await["baseline_last_failure"],
        json!({"error_code":"ACCOUNT_MISSING",
        "pool_id":chain.pools[0].id,"protocol":chain.pools[0].protocol})
    );
    assert_eq!(parser.current(&chain.key).unwrap(), original);
    node.fault.store(0, Ordering::Release);
    node.slot.store(101, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    assert!(ready().await.get("baseline_last_failure").is_none());
    let next = parser.current(&chain.key).unwrap();
    assert_eq!(next.reference.block.number_or_slot, 101);
    assert_eq!(
        next.reference.journal_seq,
        original.reference.journal_seq + 1
    );
    parser.close().await;
    drop(parser);
    task.abort();
    let _ = task.await;
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn baseline_last_failure_tracks_only_the_terminal_provider_and_clears_on_commit() {
    let (mut chain, first, first_task) = provider("blocked", 6, 70).await;
    let (backup, second, second_task) = provider("blocked", 6, 70).await;
    chain.rpc_urls.extend(backup.rpc_urls);
    let (peer, _, peer_task) = provider("unaffected", 0, 72).await;
    let (mut cfg, path) = configuration(vec![chain.clone(), peer.clone()]);
    cfg.token = "diagnostic-test".into();
    cfg.config.journal.request_timeout_ms = 10_000;
    let parser = Parser::new(cfg).unwrap();
    let authenticated = || {
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "Bearer diagnostic-test".parse().unwrap());
        headers
    };
    let report = || async {
        let (code, Json(body)) = status(
            State(parser.clone()),
            authenticated(),
            Path(chain.key.clone()),
        )
        .await
        .unwrap_err();
        assert_eq!(code, StatusCode::SERVICE_UNAVAILABLE);
        assert!(!body.to_string().contains("127.0.0.1"));
        body["baseline_last_failure"].clone()
    };
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "ACCOUNT_MISSING"
    );
    let (_, Json(denied)) = status(
        State(parser.clone()),
        HeaderMap::new(),
        Path(chain.key.clone()),
    )
    .await
    .unwrap_err();
    assert_eq!(denied, json!({"error":"UNAUTHORIZED"}));
    assert_eq!(
        report().await,
        json!({"error_code":"ACCOUNT_MISSING",
        "pool_id":chain.pools[0].id,"protocol":chain.pools[0].protocol})
    );
    let (_, Json(unaffected)) = status(
        State(parser.clone()),
        authenticated(),
        Path(peer.key.clone()),
    )
    .await
    .unwrap_err();
    assert!(unaffected.get("baseline_last_failure").is_none());

    // The first source still fails at the pool, but the terminal failure
    // belongs to the chain. A successful fallback clears both diagnostics.
    second.fault.store(2, Ordering::Release);
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "RPC_WRONG_GENESIS"
    );
    assert_eq!(report().await, json!({"error_code":"RPC_WRONG_GENESIS"}));
    second.fault.store(0, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let Json(ready) = status(
        State(parser.clone()),
        authenticated(),
        Path(chain.key.clone()),
    )
    .await
    .unwrap();
    assert!(ready.get("baseline_last_failure").is_none());
    assert_eq!(
        parser
            .current(&chain.key)
            .unwrap()
            .reference
            .online_generation,
        1
    );
    assert_eq!(first.account_reads.load(Ordering::Acquire), 3);

    let mut temporary = chain.clone();
    temporary.pools[0].id = "https://private.invalid/secret".into();
    assert_eq!(
        rpc_failure_report(
            Some(&chain),
            &temporary,
            Some(0),
            "https://private.invalid/secret"
        ),
        json!({"error_code":"BASELINE_FAILED"})
    );
    parser.close().await;
    drop(parser);
    for task in [first_task, second_task, peer_task] {
        task.abort();
        let _ = task.await;
    }
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn baseline_rpc_selection_uses_qualified_reads_and_can_recover() {
    for budget in [None, Some(10_000)] {
        let (mut chain, slow, slow_task) = provider("selection", 0, 70).await;
        slow.genesis_delay_ms.store(500, Ordering::Release);
        let (backup, fast, fast_task) = provider("selection", 0, 70).await;
        chain.rpc_urls.extend(backup.rpc_urls);
        chain.baseline_attempt_budget_ms = budget;
        let (mut cfg, path) = configuration(vec![chain.clone()]);
        cfg.config.startup.max_baseline_age_ms = 120_000;
        cfg.config.journal.request_timeout_ms = 10_000;
        cfg.token = "selection-fixture".into();
        let parser = Parser::new(cfg).unwrap();
        let advance = |slot| {
            for node in [&slow, &fast] {
                node.slot.store(slot, Ordering::Release);
            }
        };
        let calls = || [&slow, &fast].map(|p| p.genesis_calls.load(Ordering::Acquire));
        let observation = || async {
            let mut auth = HeaderMap::new();
            auth.insert("authorization", "Bearer selection-fixture".parse().unwrap());
            let Json(report) = status(State(parser.clone()), auth, Path(chain.key.clone()))
                .await
                .unwrap();
            assert!(!report.to_string().contains("127.0.0.1"));
            report
        };

        // Identical four finalized reads, only the budget setting differs.
        // Count actual requests rather than imposing a startup latency target.
        advance(106);
        parser.start().await.unwrap();
        assert_eq!(calls(), [1, 0]);
        for slot in 107..=109 {
            advance(slot);
            parser.reanchor(&chain, false).await.unwrap();
            let block = parser.current(&chain.key).unwrap().reference.block;
            assert_eq!(block.number_or_slot, slot);
        }
        assert_eq!(
            chain_status(&parser, &chain.key).await,
            StatusCode::UNAUTHORIZED
        );
        let report = observation().await;
        assert_eq!(report["recovery"]["baseline_source"], "CURRENT_CHAIN_STATE");
        assert_eq!(report["recovery"]["bounded_tail_bytes"], 0);
        assert_eq!(report["recovery"]["baseline_age_ms"], report["recovery"]["online_state_age_ms"]);
        if budget.is_none() {
            assert_eq!(calls(), [4, 0]);
            assert!(report.get("baseline_rpc_selection").is_none());
        } else {
            assert_eq!(calls(), [1, 3]);
            let selected = &report["baseline_rpc_selection"];
            let providers = &selected["providers"];
            let ids = [&chain.rpc_urls[0], &chain.rpc_urls[1]]
                .map(|url| crate::rpc::source_fingerprint(url));
            assert_eq!(selected["last_selected_sha256"], ids[1]);
            assert_eq!(providers[0]["source_sha256"], ids[0]);
            assert_eq!(providers[1]["source_sha256"], ids[1]);
            assert_eq!(providers[0]["successful_reads"], 1);
            assert_eq!(providers[1]["successful_reads"], 3);
            assert!(
                providers[0]["estimated_us"].as_u64().unwrap()
                    > providers[1]["estimated_us"].as_u64().unwrap()
            );

            // The fast source serves valid account bytes from a stale bank.
            // Only the slower source can supply the next qualified baseline.
            fast.timestamp
                .store(now_ms() / 1000 - 3600, Ordering::Release);
            advance(110);
            parser.reanchor(&chain, false).await.unwrap();
            assert_eq!(calls(), [2, 4]);
            let fallback = &observation().await["baseline_rpc_selection"];
            assert_eq!(fallback["last_selected_sha256"], ids[0]);
            let stale = &fallback["providers"][1];
            assert_eq!(stale["successful_reads"], 3);
            assert_eq!(stale["failed_reads"], 1);
            assert_eq!(stale["estimated_us"], providers[1]["estimated_us"]);
            assert_eq!(stale["cooling"], true);
            advance(111);
            parser.reanchor(&chain, false).await.unwrap();
            assert_eq!(calls(), [3, 4]);

            // Cooling cannot remove the only remaining healthy fallback.
            slow.fault.store(1, Ordering::Release);
            fast.timestamp
                .store(slow.timestamp.load(Ordering::Acquire), Ordering::Release);
            advance(112);
            parser.reanchor(&chain, false).await.unwrap();
            assert!(slow.unavailable_calls.load(Ordering::Acquire) > 0);
            assert_eq!(calls(), [3, 5]);
            let recovered = &observation().await["baseline_rpc_selection"];
            assert_eq!(recovered["last_selected_sha256"], ids[1]);
            assert_eq!(recovered["providers"][1]["cooling"], false);
        }
        parser.close().await;
        drop(parser);
        slow_task.abort();
        fast_task.abort();
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[tokio::test]
async fn baseline_rpc_selection_promoted_backup_can_exceed_half_the_budget() {
    let (mut chain, offline, offline_task) = provider("selection-budget", 1, 70).await;
    let (backup, healthy, healthy_task) = provider("selection-budget", 0, 70).await;
    chain.rpc_urls.extend(backup.rpc_urls);
    // More than the 3500 ms equal share, leaving 3000 ms for accounts,
    // validation and publication within the owner deadline.
    chain.baseline_attempt_budget_ms = Some(7_000);
    healthy.genesis_delay_ms.store(4_000, Ordering::Release);
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.config.startup.max_baseline_age_ms = 120_000;
    cfg.config.journal.request_timeout_ms = 10_000;
    let parser = Parser::new(cfg).unwrap();
    let id = crate::rpc::source_fingerprint(&chain.rpc_urls[1]);
    for slot in 106..=108 {
        healthy.slot.store(slot, Ordering::Release);
        let started = std::time::Instant::now();
        let attempt = if slot == 106 {
            parser.start().await
        } else {
            parser.reanchor(&chain, false).await
        };
        attempt.unwrap_or_else(|e| {
            panic!(
                "slot {slot} failed: {e:?} offline_calls={} {}",
                offline.unavailable_calls.load(Ordering::Acquire),
                budget_failure(&parser, &chain, &healthy, started),
            )
        });
        let reads = slot - 105;
        let block = parser.current(&chain.key).unwrap().reference.block;
        assert_eq!(block.number_or_slot, slot);
        assert_eq!(offline.unavailable_calls.load(Ordering::Acquire), 1);
        assert_eq!(healthy.genesis_calls.load(Ordering::Acquire), reads);
        let Json(report) = status(
            State(parser.clone()),
            HeaderMap::new(),
            Path(chain.key.clone()),
        )
        .await
        .unwrap();
        let selection = &report["baseline_rpc_selection"];
        assert_eq!(selection["last_selected_sha256"], id);
        let sources = &selection["providers"];
        assert_eq!(sources[0]["failed_reads"], 1);
        assert_eq!(sources[0]["cooling"], true);
        assert_eq!(sources[1]["successful_reads"], reads);
        assert_eq!(sources[1]["failed_reads"], 0);
        assert_eq!(sources[1]["cooling"], false);
    }
    parser.close().await;
    drop(parser);
    offline_task.abort();
    healthy_task.abort();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn baseline_rpc_selection_isolated_across_chains_with_shared_endpoints() {
    let (mut a, first, first_task) = provider("selection-shared", 0, 70).await;
    let (backup, second, second_task) = provider("selection-shared", 0, 70).await;
    a.rpc_urls.extend(backup.rpc_urls);
    a.baseline_attempt_budget_ms = Some(10_000);
    let mut b = a.clone();
    b.key.push_str("-peer");
    let (mut cfg, path) = configuration(vec![a.clone(), b.clone()]);
    cfg.config.journal.request_timeout_ms = 10_000;
    let parser = Parser::new(cfg).unwrap();
    parser.reanchor(&a, true).await.unwrap();
    parser.reanchor(&b, true).await.unwrap();
    assert_eq!(first.genesis_calls.load(Ordering::Acquire), 2);
    assert_eq!(second.genesis_calls.load(Ordering::Acquire), 0);
    parser.reanchor(&a, false).await.unwrap();
    assert_eq!(second.genesis_calls.load(Ordering::Acquire), 1);
    let Json(status_b) = status(State(parser.clone()), HeaderMap::new(), Path(b.key))
        .await
        .unwrap();
    let observations = &status_b["baseline_rpc_selection"]["providers"];
    assert_eq!(observations[0]["successful_reads"], 1);
    assert_eq!(observations[1]["successful_reads"], 0);
    parser.close().await;
    drop(parser);
    first_task.abort();
    second_task.abort();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn head_first_skips_stale_rpc_baselines_and_rejects_all_stale() {
    for all_stale in [false, true] {
        let (mut chain, primary, primary_task) = provider("baseline-age", 0, 70).await;
        let (backup_chain, backup, backup_task) = provider("baseline-age", 0, 72).await;
        chain.rpc_urls.extend(backup_chain.rpc_urls);
        let old = now_ms() / 1000 - 3600;
        primary.timestamp.store(old, Ordering::Release);
        if all_stale {
            backup.timestamp.store(old, Ordering::Release);
        }
        let (mut cfg, path) = configuration(vec![chain.clone()]);
        cfg.config.startup.max_baseline_age_ms = 30_000;
        cfg.config.journal.request_timeout_ms = 10_000;
        let (wal_path, limits) = configured_wal(&cfg, &chain.key);
        let parser = Parser::new(cfg).unwrap();
        let result = parser.start().await;
        if all_stale {
            assert_eq!(result.unwrap_err().0, "BASELINE_TOO_OLD");
            assert_eq!(
                chain_status(&parser, &chain.key).await,
                StatusCode::SERVICE_UNAVAILABLE
            );
        } else {
            result.unwrap();
            let snapshot = parser.current(&chain.key).unwrap();
            assert_eq!(snapshot.reference.block.hash, backup.hash);
            assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::OK);
        }
        assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 1);
        assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 1);
        parser.close().await;
        primary_task.abort();
        backup_task.abort();
        drop(parser);
        let wal = SourceWal::open_read_only(&wal_path, &chain.key, limits).unwrap();
        assert_eq!(
            wal.status()["baseline_reads"],
            if all_stale { 0 } else { 1 }
        );
        drop(wal);
        if !all_stale {
            let (snapshot, _, _) = crate::rpc::replay_baseline(&wal_path, &chain, limits, None)
                .await
                .unwrap();
            assert_eq!(snapshot.reference.block.hash, backup.hash);
        }
        std::fs::remove_dir_all(path).unwrap();
    }
}

#[tokio::test]
async fn finalized_refresh_advances_on_backup_after_primary_http_failure() {
    finalized_refresh_uses_backup(1).await;
}

#[tokio::test]
async fn finalized_refresh_advances_on_backup_after_primary_timeout() {
    finalized_refresh_uses_backup(3).await;
}

async fn finalized_refresh_uses_backup(primary_fault: u8) {
    let (mut chain, primary, primary_task) = provider("finalized-failover", 0, 70).await;
    let (backup_chain, backup, backup_task) = provider("finalized-failover", 0, 70).await;
    chain.rpc_urls.extend(backup_chain.rpc_urls);
    backup.slot.store(101, Ordering::Release);
    let (mut cfg, path) = configuration(vec![chain.clone()]);
    cfg.config.journal.request_timeout_ms = 5000;
    cfg.token = "failover-fixture".into();
    let (wal_path, limits) = configured_wal(&cfg, &chain.key);
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let initial = parser.current(&chain.key).unwrap().reference;
    assert_eq!(initial.block.number_or_slot, 100);
    assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 1);
    assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 0);

    primary.fault.store(primary_fault, Ordering::Release);
    parser.tick().await;
    let current = parser.current(&chain.key).unwrap().reference;
    if primary_fault == 1 {
        assert!(primary.unavailable_calls.load(Ordering::Acquire) > 0);
    } else {
        assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 2);
    }
    assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 1);
    assert_eq!(current.block.number_or_slot, 101);
    assert_eq!(current.block.parent_hash, initial.block.hash);
    assert_eq!(current.writer_epoch, initial.writer_epoch);
    assert_eq!(current.canonical_epoch, initial.canonical_epoch);
    assert_eq!(current.online_generation, initial.online_generation + 1);
    assert_eq!(current.journal_seq, initial.journal_seq + 1);
    backup.head_slot.store(103, Ordering::Release);
    backup.parent_of_103.store(101, Ordering::Release);
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer failover-fixture".parse().unwrap());
    assert_eq!(
        status(
            State(parser.clone()),
            headers.clone(),
            Path(chain.key.clone())
        )
        .await
        .into_response()
        .status(),
        StatusCode::OK
    );
    let Json(observation) = quote_head(State(parser.clone()), headers, Path(chain.key.clone()))
        .await
        .unwrap();
    assert_eq!(observation["snapshotRef"], json!(current));
    assert_eq!(observation["observedHead"]["number_or_slot"], 103);
    assert_eq!(
        observation["observedHead"]["parent_hash"],
        current.block.hash
    );

    parser.close().await;
    primary_task.abort();
    backup_task.abort();
    drop(parser);
    let (replayed, number, _) = crate::rpc::replay_baseline(&wal_path, &chain, limits, None)
        .await
        .unwrap();
    assert_eq!(number, 2);
    assert_eq!(replayed.reference.block, current.block);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn finalized_refresh_skips_fresh_but_regressed_provider_slots() {
    let (mut chain, primary, primary_task) = provider("finalized-refresh", 1, 70).await;
    let (backup_chain, backup, backup_task) = provider("finalized-refresh", 0, 72).await;
    assert_eq!(chain.confirmation_tag, "finalized");
    let primary_only = chain.clone();
    chain.rpc_urls.extend(backup_chain.rpc_urls);
    backup.slot.store(101, Ordering::Release);
    let (cfg, path) = configuration(vec![chain.clone()]);
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    assert_eq!(
        parser
            .current(&chain.key)
            .unwrap()
            .reference
            .block
            .number_or_slot,
        101
    );

    primary.fault.store(0, Ordering::Release);
    primary.slot.store(103, Ordering::Release);
    assert_eq!(
        parser.reanchor(&primary_only, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_PARENT_CONFLICT"
    );
    primary.slot.store(100, Ordering::Release);
    backup.parent_of_103.store(101, Ordering::Release);
    backup.slot.store(103, Ordering::Release);
    parser.tick().await;
    let current = parser.current(&chain.key).unwrap().reference;
    assert_eq!(current.block.number_or_slot, 103);
    assert_eq!(primary.genesis_calls.load(Ordering::Acquire), 2);
    assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 2);

    backup.slot.store(101, Ordering::Release);
    // A stale account context is rejected before a baseline can be assembled.
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "ACCOUNT_CONTEXT_BEFORE_FINALIZED"
    );
    assert_eq!(parser.current(&chain.key).unwrap().reference, current);
    parser.close().await;
    primary_task.abort();
    backup_task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn finalized_refresh_rejects_conflicting_hash_and_direct_parent() {
    let (mut chain, primary, primary_task) = provider("finalized-conflict", 1, 70).await;
    let (backup_chain, backup, backup_task) = provider("finalized-conflict", 0, 72).await;
    assert_eq!(chain.confirmation_tag, "finalized");
    let primary_only = chain.clone();
    chain.rpc_urls.extend(backup_chain.rpc_urls);
    let (cfg, path) = configuration(vec![chain.clone()]);
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let previous = parser.current(&chain.key).unwrap().reference;
    assert_eq!(previous.block.number_or_slot, 100);
    assert_eq!(previous.block.hash, backup.hash);

    primary.fault.store(0, Ordering::Release);
    assert_eq!(
        parser.reanchor(&primary_only, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_CONFLICT"
    );
    parser.reanchor(&chain, false).await.unwrap();
    assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 2);
    assert_eq!(parser.current(&chain.key).unwrap().reference, previous);

    primary.slot.store(101, Ordering::Release);
    assert_eq!(
        parser.reanchor(&primary_only, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_PARENT_CONFLICT"
    );
    backup.fault.store(1, Ordering::Release);
    parser.tick().await;
    assert!(parser.current(&chain.key).is_err());
    backup.fault.store(0, Ordering::Release);
    backup.slot.store(101, Ordering::Release);
    parser.tick().await;
    let recovered = parser.current(&chain.key).unwrap().reference;
    assert_eq!(recovered.block.number_or_slot, 101);
    assert_eq!(recovered.block.parent_hash, previous.block.hash);
    assert_eq!(recovered.canonical_epoch, previous.canonical_epoch);
    parser.close().await;
    primary_task.abort();
    backup_task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn finalized_refresh_rejects_conflicting_header_for_same_hash() {
    let (mut chain, primary, primary_task) = provider("finalized-header", 1, 72).await;
    let (backup_chain, backup, backup_task) = provider("finalized-header", 0, 72).await;
    primary
        .timestamp
        .store(backup.timestamp.load(Ordering::Acquire), Ordering::Release);
    let primary_only = chain.clone();
    chain.rpc_urls.extend(backup_chain.rpc_urls);
    let (cfg, path) = configuration(vec![chain.clone()]);
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let previous = parser.current(&chain.key).unwrap().reference;
    assert_eq!(previous.block.hash, primary.hash);

    primary.fault.store(0, Ordering::Release);
    primary.parent_hash_of_100.store(73, Ordering::Release);
    assert_eq!(
        parser.reanchor(&primary_only, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_CONFLICT"
    );
    assert_eq!(parser.current(&chain.key).unwrap().reference, previous);

    parser.reanchor(&chain, false).await.unwrap();
    assert_eq!(backup.genesis_calls.load(Ordering::Acquire), 2);
    assert_eq!(parser.current(&chain.key).unwrap().reference, previous);
    parser.close().await;
    primary_task.abort();
    backup_task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn normal_rpc_reanchor_reconciles_uncertain_local_store() {
    let (chain, source, server) = provider("uncertain-owner-rpc", 0, 70).await;
    let (config, path) = configuration(vec![chain.clone()]);
    let parser = Parser::new(config).unwrap();
    parser.start().await.unwrap();

    let before = parser.current(&chain.key).unwrap();
    let mut pending = before.clone();
    pending.reference.online_generation += 1;
    pending.reference.journal_seq += 1;
    let old_session = {
        let mut store = parser.stores[&chain.key].lock().unwrap();
        store
            .prepare(&Unit {
                kind: "ONLINE_BASELINE_COMMIT".into(),
                snapshot: pending.clone(),
                normalized_facts: None,
            })
            .unwrap();
        store.mark_uncertain();
        store.scope_session
    };
    assert_eq!(
        chain_status(&parser, &chain.key).await,
        StatusCode::SERVICE_UNAVAILABLE
    );

    source.slot.store(103, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::OK);
    let recovered = parser.current(&chain.key).unwrap().reference;
    assert_eq!(recovered.block.number_or_slot, 103);
    assert_eq!(recovered.journal_seq, before.reference.journal_seq + 1);
    assert_ne!(recovered, pending.reference);
    {
        let store = parser.stores[&chain.key].lock().unwrap();
        assert!(store.scope_session > old_session);
        assert!(!store.is_uncertain());
        assert!(store.prepared().unwrap().is_none());
        let records = store.journal(before.reference.journal_seq, 10).unwrap();
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].reference, recovered);
    }

    let mut conflicting = parser.current(&chain.key).unwrap();
    conflicting.source = "conflicting prepared source".into();
    let conflict = serde_json::to_vec(&Unit {
        kind: "ONLINE_BASELINE_COMMIT".into(),
        snapshot: conflicting,
        normalized_facts: None,
    })
    .unwrap();
    let mut previous_session = {
        let mut store = parser.stores[&chain.key].lock().unwrap();
        let mut writes = rocksdb::WriteOptions::default();
        writes.set_sync(true);
        // Bypass prepare validation to simulate conflicting durable evidence.
        store
            .db
            .put_opt(b"online/prepared", &conflict, &writes)
            .unwrap();
        store.mark_uncertain();
        store.scope_session
    };
    source.slot.store(105, Ordering::Release);
    for _ in 0..2 {
        assert_eq!(
            parser.reanchor(&chain, false).await.unwrap_err().0,
            "LOCAL_PREPARED_COMMIT_CONFLICT"
        );
        assert_eq!(
            chain_status(&parser, &chain.key).await,
            StatusCode::SERVICE_UNAVAILABLE
        );
        let store = parser.stores[&chain.key].lock().unwrap();
        assert!(store.is_uncertain());
        assert!(store.scope_session > previous_session);
        previous_session = store.scope_session;
        assert_eq!(store.previous().as_ref(), Some(&recovered));
        assert_eq!(
            store.db.get(b"online/prepared").unwrap().as_deref(),
            Some(conflict.as_slice())
        );
    }

    parser.close().await;
    server.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[test]
fn finalized_rpc_floor_retains_the_newest_confirmed_block() {
    let journal = crate::owner_baseline::snapshot(now_ms()).reference;
    let mut local = journal.block.clone();
    local.number_or_slot -= 1;
    assert_eq!(
        finalized_rpc_floor(Some(local.clone()), Some(&journal)).unwrap(),
        Some(journal.block.clone())
    );
    assert_eq!(
        check_finalized_rpc_position(&local, &journal.block)
            .unwrap_err()
            .0,
        "FINALIZED_BASELINE_REGRESSION"
    );
    local = journal.block.clone();
    assert!(check_finalized_rpc_position(&local, &journal.block).is_ok());
    local.timestamp_ms -= 1;
    assert_eq!(
        finalized_rpc_floor(Some(local.clone()), Some(&journal))
            .unwrap_err()
            .0,
        "FINALIZED_BASELINE_CONFLICT"
    );
    local.number_or_slot += 1;
    assert_eq!(
        finalized_rpc_floor(Some(local.clone()), Some(&journal)).unwrap(),
        Some(local.clone())
    );
    assert_eq!(
        finalized_rpc_floor(Some(local.clone()), None).unwrap(),
        Some(local)
    );
}

#[tokio::test]
async fn finalized_refresh_checks_the_committed_block_across_a_gap_and_replays_it() {
    let (mut chain, primary, primary_task) = provider("finalized-gap", 1, 70).await;
    let (backup_chain, backup, backup_task) = provider("finalized-gap", 0, 72).await;
    let primary_only = chain.clone();
    chain.rpc_urls.extend(backup_chain.rpc_urls);
    let (cfg, path) = configuration(vec![chain.clone()]);
    let (wal_path, limits) = configured_wal(&cfg, &chain.key);
    let parser = Parser::new(cfg).unwrap();
    parser.start().await.unwrap();
    let previous = parser.current(&chain.key).unwrap().reference.block;

    primary.fault.store(0, Ordering::Release);
    for source in [&primary, &backup] {
        source.parent_of_103.store(101, Ordering::Release);
        source.slot.store(103, Ordering::Release);
    }
    assert_eq!(
        parser.reanchor(&primary_only, false).await.unwrap_err().0,
        "FINALIZED_BASELINE_ANCESTOR_CONFLICT"
    );
    assert_eq!(
        parser.current(&chain.key).unwrap().reference.block,
        previous
    );

    parser.reanchor(&chain, false).await.unwrap();
    let recovered = parser.current(&chain.key).unwrap().reference.block;
    assert_eq!(recovered.number_or_slot, 103);
    parser.close().await;
    primary_task.abort();
    backup_task.abort();
    drop(parser);

    let (initial, _, initial_read) =
        crate::rpc::replay_baseline(&wal_path, &chain, limits, Some(1))
            .await
            .unwrap();
    assert_eq!(initial.reference.block, previous);
    assert!(initial_read.finalized_ancestor.is_none());
    let (latest, number, read) = crate::rpc::replay_baseline(&wal_path, &chain, limits, None)
        .await
        .unwrap();
    assert_eq!(number, 2);
    assert_eq!(latest.reference.block, recovered);
    assert_eq!(read.finalized_ancestor, Some(previous));
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn head_first_keeps_long_outages_and_new_finalized_slots_in_one_unclaimed_range() {
    let (chain, source, server) = provider("history-long-gap", 0, 70).await;
    let (mut config, path) = configuration(vec![chain.clone()]);
    config.config.history.enabled = true;
    config.config.history.max_worker_share = 0.0;
    config.config.startup.max_baseline_age_ms = 120_000;
    let was_online = Parser::new(config.clone()).unwrap();
    was_online.start().await.unwrap();
    let old = was_online.current(&chain.key).unwrap().reference;
    assert_eq!(old.block.number_or_slot, 100);
    was_online.close().await;
    drop(was_online);

    let mut head = old.block.number_or_slot;
    let mut known_gaps = Vec::new();
    for gap in [9_000, 216_000, 6_480_000] {
        let previous_head = head;
        head += gap;
        source.slot.store(head, Ordering::Release);
        let started = std::time::Instant::now();
        let parser = Parser::new(config.clone()).unwrap();
        parser.start().await.unwrap();
        assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::OK);
        let snapshot = parser.current(&chain.key).unwrap();
        assert_eq!(snapshot.reference.block.number_or_slot, head);
        assert_eq!(snapshot.reference.canonical_epoch, old.canonical_epoch);
        known_gaps.push(xone_domain::Gap {
            from: previous_head + 1,
            to: head - 1,
            reason: "HEAD_FIRST_HISTORY_DECOUPLED".into(),
        });
        assert_eq!(snapshot.history_gaps, known_gaps);
        eprintln!(
            "controlled history outage: {gap} slots, online parser ready in {} ms",
            started.elapsed().as_millis()
        );

        if gap == 6_480_000 {
            for _ in 0..160 {
                head += 1;
                source.slot.store(head, Ordering::Release);
                parser.reanchor(&chain, false).await.unwrap();
            }
            let current = parser.current(&chain.key).unwrap();
            assert_eq!(current.reference.block.number_or_slot, head);
            assert_eq!(current.history_gaps, known_gaps);
        }
        let queue = parser.history.status(&chain.key).unwrap().queue.unwrap();
        assert_eq!(queue.head.unwrap().slot, head);
        assert_eq!(queue.next_tail_to_enqueue, head);
        assert!(!queue.gap_sync_pending);
        assert_eq!(queue.records, 0);
        assert_eq!(queue.jobs.len(), 1);
        let range = &queue.jobs[0];
        assert_eq!(
            (range.from, range.to, range.next),
            (100, head - 1, Some(100))
        );
        assert_eq!(range.bound_head.slot, head);
        assert_eq!(source.history_reads.load(Ordering::Acquire), 0);
        assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::OK);
        parser.close().await;
    }
    server.abort();
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn finalized_http_refresh_preserves_an_inflight_history_page() {
    use crate::history_queue::HistoryPhase;

    let (chain, accounts) = crate::owner_baseline::normal_bank::archive();
    let accounts = accounts
        .into_iter()
        .map(|(id, account)| {
            (
                id,
                json!({"owner":account.owner,"data":[STANDARD.encode(account.data),"base64"],
                      "executable":false,"lamports":1}),
            )
        })
        .collect();
    let (chain, source, server) =
        serve_provider("history-refresh", 0, 70, now_ms() / 1000, chain, accounts).await;
    let (mut config, path) = configuration(vec![chain.clone()]);
    config.config.history.enabled = true;
    config.config.history.max_worker_share = 0.25;
    config.config.journal.request_timeout_ms = 5_000;
    let parser = Parser::new(config).unwrap();
    parser.start().await.unwrap();

    source.slot.store(103, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    wait_until(|| source.history_reads.load(Ordering::Acquire) == 1).await;
    let history = || parser.history.status(&chain.key).unwrap().queue.unwrap();
    let before = history();
    let held = &before.jobs[0];
    assert_eq!((held.from, held.to, held.next), (100, 102, Some(100)));
    assert_eq!(held.phase, HistoryPhase::Running);
    assert_eq!(held.bound_head.slot, 103);

    source.slot.store(105, Ordering::Release);
    source.fault.store(5, Ordering::Release);
    assert_eq!(
        parser.reanchor(&chain, false).await.unwrap_err().0,
        "BLOCK_PARENT_SLOT_INVALID"
    );
    assert_eq!(
        parser
            .current(&chain.key)
            .unwrap()
            .reference
            .block
            .number_or_slot,
        103
    );
    assert_eq!(history().epoch, before.epoch);
    source.fault.store(0, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let online = parser.current(&chain.key).unwrap().reference;
    assert_eq!(online.block.number_or_slot, 105);
    let refreshed = history();
    assert!(refreshed.online_generation > before.online_generation);
    assert_eq!(refreshed.epoch, before.epoch);
    assert_eq!(refreshed.canonical_revision, before.canonical_revision);
    assert_eq!(refreshed.head.as_ref().unwrap().slot, 105);
    let active = refreshed.jobs.iter().find(|job| job.id == held.id).unwrap();
    assert_eq!(active.phase, HistoryPhase::Running);
    assert_eq!(active.attempt, held.attempt);
    assert_eq!(active.bound_head, held.bound_head);
    assert!(refreshed
        .jobs
        .iter()
        .any(|job| job.from == 103 && job.to == 104));

    source.history_resume.add_permits(1);
    wait_until(|| {
        parser
            .history
            .status(&chain.key)
            .unwrap()
            .queue
            .is_some_and(|queue| queue.records == 1)
    })
    .await;
    let committed = history();
    assert_eq!(committed.covered_ranges.len(), 1);
    assert_eq!(
        (
            committed.covered_ranges[0].from,
            committed.covered_ranges[0].to
        ),
        (100, 102)
    );
    let completed = committed.jobs.iter().find(|job| job.id == held.id).unwrap();
    assert_eq!(completed.phase, HistoryPhase::Complete);
    assert_eq!(completed.attempt, held.attempt);
    assert_eq!(parser.current(&chain.key).unwrap().reference, online);

    parser.close().await;
    server.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn finalized_history_uses_its_own_rpc_while_online_state_advances() {
    let (chain, online, online_task) = provider("history-rpc-split", 0, 70).await;
    let (history_chain, archive_source, history_task) = provider("history-rpc-split", 0, 70).await;
    let (mut config, path) = configuration(vec![chain.clone()]);
    config.config.history.enabled = true;
    config
        .config
        .history
        .solana_rpc_urls
        .insert(chain.key.clone(), history_chain.rpc_urls.clone());
    config.config.journal.request_timeout_ms = 5_000;
    let parser = Parser::new(config).unwrap();
    parser.start().await.unwrap();
    assert_eq!(archive_source.genesis_calls.load(Ordering::Acquire), 0);

    online.slot.store(103, Ordering::Release);
    archive_source.slot.store(103, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    wait_until(|| archive_source.history_reads.load(Ordering::Acquire) == 1).await;
    online.slot.store(105, Ordering::Release);
    parser.reanchor(&chain, false).await.unwrap();
    let current = parser.current(&chain.key).unwrap().reference;
    assert_eq!(current.block.number_or_slot, 105);
    assert_eq!(chain_status(&parser, &chain.key).await, StatusCode::OK);
    archive_source.history_resume.add_permits(1);
    let queue = || parser.history.status(&chain.key).unwrap().queue;
    wait_until(|| queue().is_some_and(|status| status.records == 1)).await;
    let status = queue().unwrap();
    assert_eq!(status.covered_ranges.len(), 1);
    assert_eq!(
        (status.covered_ranges[0].from, status.covered_ranges[0].to),
        (100, 102)
    );
    let expected =
        xone_domain::hash(&("public-solana-rpc-history-v1", &history_chain.rpc_urls[0])).unwrap();
    assert_eq!(status.dataset.unwrap().source_fingerprint, expected);
    assert_eq!(
        status.last_rpc_source_fingerprint.as_deref(),
        Some(expected.as_str())
    );
    assert_eq!(parser.current(&chain.key).unwrap().reference, current);
    assert!(online.account_reads.load(Ordering::Acquire) > 0);
    assert_eq!(online.history_reads.load(Ordering::Acquire), 0);
    assert_eq!(archive_source.account_reads.load(Ordering::Acquire), 0);

    parser.close().await;
    online_task.abort();
    history_task.abort();
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_all_failed_startup_returns_first_source_error_and_never_becomes_ready() {
    let (a, _, a_task) = provider("a", 1, 70).await;
    let (b, _, b_task) = provider("b", 2, 72).await;
    let (cfg, path) = configuration(vec![a.clone(), b.clone()]);
    let parser = Parser::new(cfg).unwrap();
    assert_eq!(parser.start().await.unwrap_err().0, "RPC_HTTP_STATUS");
    assert!(
        parser.pending_start(&a.key) && parser.pending_start(&b.key),
        "did not attempt both failed chains"
    );
    assert_eq!(
        startup(State(parser.clone()))
            .await
            .into_response()
            .status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(
        ready(State(parser.clone())).await.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert!(parser.current(&a.key).is_err() && parser.current(&b.key).is_err());
    parser.close().await;
    a_task.abort();
    b_task.abort();
    let _ = a_task.await;
    let _ = b_task.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_partial_restart_retry_advances_only_failed_chain_writer_once() {
    let (a, failed, a_task) = provider("restart-a", 0, 70).await;
    let (b, _, b_task) = provider("restart-b", 0, 72).await;
    let (cfg, path) = configuration(vec![a.clone(), b.clone()]);
    let first = Parser::new(cfg.clone()).unwrap();
    first.start().await.unwrap();
    wait_until(|| first.current(&a.key).is_ok() && first.current(&b.key).is_ok()).await;
    let old = first.current(&a.key).unwrap().reference;
    first.close().await;
    drop(first);

    failed.fault.store(1, Ordering::Release);
    let restarted = Parser::new(cfg).unwrap();
    restarted.start().await.unwrap();
    wait_until(|| restarted.pending_start(&a.key)).await;
    assert!(restarted.current(&a.key).is_err());
    let healthy = restarted.current(&b.key).unwrap();
    failed.fault.store(0, Ordering::Release);
    restarted.tick().await;
    let recovered = restarted.current(&a.key).unwrap();
    assert_eq!(recovered.reference.writer_epoch, old.writer_epoch + 1);
    assert_eq!(
        recovered.reference.online_generation,
        old.online_generation + 1
    );
    assert_eq!(recovered.reference.canonical_epoch, old.canonical_epoch);
    assert_eq!(restarted.current(&b.key).unwrap(), healthy);
    restarted.tick().await;
    assert_eq!(
        restarted.current(&a.key).unwrap(),
        recovered,
        "retry kept startup allocation enabled"
    );
    assert_eq!(restarted.current(&b.key).unwrap(), healthy);
    restarted.close().await;
    a_task.abort();
    b_task.abort();
    let _ = a_task.await;
    let _ = b_task.await;
    drop(restarted);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_legitimate_standby_starts_but_closed_start_does_not_succeed() {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let (test_cfg, path) = configuration(std::mem::take(&mut cfg.config.chains));
    let parser =
        Parser::with_source(test_cfg, Some(Arc::new(|_| Err(err("LEASE_NOT_OWNED"))))).unwrap();
    parser.start().await.unwrap();
    assert_eq!(
        ready(State(parser.clone())).await.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    parser.close().await;
    assert_eq!(
        parser.start().await.unwrap_err().0,
        "PARSER_ALREADY_STARTED_OR_CLOSED"
    );
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_close_during_source_acquisition_cannot_return_partial_startup_success() {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let (test_cfg, path) = configuration(std::mem::take(&mut cfg.config.chains));
    let mut parser = Parser::with_source(test_cfg, Some(Arc::new(|_| Err(err("unused"))))).unwrap();
    let stop = parser.stream_stop.clone();
    let snapshot = crate::owner_baseline::snapshot(now_ms());
    parser.source = Some(Arc::new(move |_| {
        stop.send_replace(true);
        Ok(snapshot.clone())
    }));
    assert_eq!(
        parser.start().await.unwrap_err().0,
        "PARSER_ALREADY_STARTED_OR_CLOSED"
    );
    assert!(!parser.started.load(Ordering::Acquire));
    assert!(parser.current("solana:localnet").is_err());
    assert!(
        parser.stores["solana:localnet"]
            .lock()
            .unwrap()
            .previous()
            .is_none(),
        "source acquisition completed after close but still published a baseline"
    );
    parser.close().await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_close_releases_task_registry_before_waiting_for_stream_exit() {
    let mut cfg = xone_config::load("../../config/config-test.yaml", "chain-parser-rust").unwrap();
    let (test_cfg, path) = configuration(std::mem::take(&mut cfg.config.chains));
    let parser = Parser::with_source(test_cfg, Some(Arc::new(|_| Err(err("unused"))))).unwrap();
    let exit = Arc::new(tokio::sync::Notify::new());
    let release = exit.clone();
    parser
        .stream_tasks
        .lock()
        .await
        .push(tokio::spawn(async move {
            release.notified().await;
        }));
    let closing = parser.clone();
    let close = tokio::spawn(async move { closing.close().await });
    // Keep the stream alive until close has drained its handle. This proves
    // that the registry remains available while close waits for task exit.
    let drained = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let tasks = parser.stream_tasks.lock().await;
            if *parser.stream_stop.borrow() && tasks.is_empty() {
                return;
            }
            drop(tasks);
            tokio::task::yield_now().await;
        }
    })
    .await;
    exit.notify_one();
    tokio::time::timeout(Duration::from_secs(2), close)
        .await
        .unwrap()
        .unwrap();
    assert!(
        drained.is_ok(),
        "close held the task registry while joining"
    );
    assert!(parser.stream_tasks.lock().await.is_empty());
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn rust_failed_initial_stream_revocation_isolated_then_retried_by_tick() {
    let (a, _, a_task) = provider("stream", 0, 70).await;
    let (b, _, b_task) = provider("rpc", 0, 72).await;
    let (mut cfg, path) = configuration(vec![a.clone(), b.clone()]);
    // The healthy peer also reads its RPC source on tick, including under suite contention.
    cfg.config.journal.request_timeout_ms = 30_000;
    cfg.config.yellowstone.insert(a.key.clone(), serde_json::from_value(json!({
        "endpoint":"http://127.0.0.1:1","source_id":"startup-test",
        "proto_commit":"10f0af69d150637d8e3eaaf83b179d640988dd3c","allow_loopback_plaintext":true,
        "connect_timeout_ms":50,"idle_timeout_ms":100,"wal_ack_timeout_ms":1000,"reconnect_delay_ms":10,
        "max_frame_bytes":1048576,"max_wal_bytes":8388608,"max_wal_records":1000,"max_replay_records":100,
        "max_replay_slots":32,"max_stream_bytes":8388608,"max_stream_slots":32,"max_stream_updates":1024,
        "max_manifest_bytes":1048576,"max_catalog_pools":16,"manifest_directory":"missing-manifests",
        "catalog_file":"missing-catalog.json"})).unwrap());
    let parser = Parser::new(cfg).unwrap();
    parser.stores[&a.key]
        .lock()
        .unwrap()
        .db
        .put(b"online/prepared", b"invalid-json")
        .unwrap();
    parser.start().await.unwrap();
    wait_until(|| parser.pending_start(&a.key)).await;
    assert_eq!(
        parser.pending_starts.lock().unwrap()[&a.key],
        "PREPARED_CORRUPT"
    );
    assert!(parser.stream_tasks.lock().await.is_empty());
    assert!(
        !parser.source_wals.contains_key(&a.key),
        "stream chain must not fall back to RPC"
    );
    assert_eq!(
        chain_status(&parser, &a.key).await,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let healthy = parser.current(&b.key).unwrap();
    parser.stores[&a.key]
        .lock()
        .unwrap()
        .db
        .delete(b"online/prepared")
        .unwrap();
    parser.tick().await;
    assert!(!parser.pending_start(&a.key));
    assert_eq!(parser.stream_tasks.lock().await.len(), 1);
    assert_eq!(
        chain_status(&parser, &a.key).await,
        StatusCode::SERVICE_UNAVAILABLE,
        "starting a stream task must not invent a qualified bank"
    );
    assert_eq!(parser.current(&b.key).unwrap(), healthy);
    parser.close().await;
    a_task.abort();
    b_task.abort();
    let _ = a_task.await;
    let _ = b_task.await;
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}
