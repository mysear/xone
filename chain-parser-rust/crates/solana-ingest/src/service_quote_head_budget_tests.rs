use super::*;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

const BUDGET: &str = "x-xone-head-budget-ms";
const KEY: &str = "solana:localnet";

fn headers(budget: &str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer quote-budget".parse().unwrap());
    headers.insert(BUDGET, budget.parse().unwrap());
    headers
}

#[test]
fn head_budget_matches_deterministic_corpus() {
    let mut corpus = Vec::new();
    for i in 0..120u64 {
        corpus.push(((i * 499) % 60_000 + 1).to_string());
    }
    for i in 0..80u64 {
        corpus.push(match i % 8 {
            0 => String::new(),
            1 => "0".into(),
            2 => format!("0{i}"),
            3 => format!("-{i}"),
            4 => format!("+{i}"),
            5 => format!(" {i} "),
            6 => format!("{i}x"),
            _ => format!("{}", 60_001 + i),
        });
    }
    for i in 0..20 {
        corpus.push(format!("999999999999999999999999{i}"));
    }
    assert!(corpus.len() >= 200);
    for (raw, expected) in [
        ("101", 101),
        ("250", 250),
        ("999", 999),
        ("5000", 5000),
        ("60000", 60000),
    ] {
        let mut map = HeaderMap::new();
        map.insert("x-xone-head-budget-ms", raw.parse().unwrap());
        assert_eq!(super::bank_wait::head_budget_ms(&map), Some(expected));
    }
    for raw in ["60001", "100000"] {
        let mut map = HeaderMap::new();
        map.insert("x-xone-head-budget-ms", raw.parse().unwrap());
        assert_eq!(super::bank_wait::head_budget_ms(&map), None);
    }
    for raw in corpus {
        let mut map = HeaderMap::new();
        map.insert("x-xone-head-budget-ms", raw.parse().unwrap());
        let expected = if !raw.is_empty()
            && raw.len() <= 5
            && (raw.len() == 1 || !raw.starts_with('0'))
            && raw.bytes().all(|b| b.is_ascii_digit())
        {
            raw.parse::<u64>().ok().filter(|v| (1..=60_000).contains(v))
        } else {
            None
        };
        assert_eq!(super::bank_wait::head_budget_ms(&map), expected, "{raw:?}");
    }
    let mut duplicate = HeaderMap::new();
    duplicate.append("x-xone-head-budget-ms", "250".parse().unwrap());
    duplicate.append("x-xone-head-budget-ms", "250".parse().unwrap());
    assert_eq!(super::bank_wait::head_budget_ms(&duplicate), None);
}

#[tokio::test]
async fn quote_head_caps_bank_wait_and_releases_subscription() {
    let (mut cfg, path) = scope_tests::normal_yellowstone_config("head-budget");
    cfg.token = "quote-budget".into();
    let mut parser = Parser::new(cfg).unwrap();
    parser.stream_update(KEY, |status| {
        status.phase = "PUBLISHING_BANK".into();
        status.session_committed = true;
        status.published_bank_slot = Some(100);
        status.complete_bank_slot = Some(101);
    });
    for (configured, budget, wait, expected) in [(2_000, "50", "100", 50)] {
        Arc::make_mut(&mut parser.config)
            .config
            .journal
            .request_timeout_ms = configured;
        let mut headers = headers(budget);
        headers.insert("x-xone-wait-bank-ms", wait.parse().unwrap());
        let started = Instant::now();
        let request = quote_head(State(parser.clone()), headers, Path(KEY.into()));
        tokio::pin!(request);
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        let first_poll = request.as_mut().poll(&mut cx);
        let error = if first_poll.is_pending() {
            assert_eq!(parser.bank_signals[KEY].receiver_count(), 1);
            request.await.unwrap_err()
        } else {
            match first_poll {
                std::task::Poll::Ready(result) => result.unwrap_err(),
                std::task::Poll::Pending => unreachable!(),
            }
        };
        let elapsed = started.elapsed().as_millis();
        assert_eq!(error.1 .0["error"], "QUOTE_HEAD_UNAVAILABLE");
        assert!(
            (expected..=expected + 120).contains(&elapsed),
            "{elapsed} ms"
        );
        assert_eq!(parser.bank_signals[KEY].receiver_count(), 0);
    }
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

fn rpc_parser(label: &str, urls: Vec<String>) -> (Parser, std::path::PathBuf) {
    let (mut cfg, path) = scope_tests::normal_yellowstone_config(label);
    cfg.token = "quote-budget".into();
    cfg.config.yellowstone.clear();
    cfg.config.chains[0].rpc_urls = urls;
    cfg.config.chains[0].baseline_attempt_budget_ms = Some(1_000);
    let parser = Parser::new(cfg).unwrap();
    let snapshot = crate::owner_baseline::snapshot(now_ms() / 1_000 * 1_000);
    parser.stores[KEY]
        .lock()
        .unwrap()
        .publish_baseline(snapshot)
        .unwrap();
    (parser, path)
}

// Delay the real HTTP client's connection phase without opening a network socket.
struct SlowResolver(mpsc::UnboundedSender<(String, oneshot::Receiver<()>)>);

impl reqwest::dns::Resolve for SlowResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let (done, dropped) = oneshot::channel();
        self.0.send((name.as_str().into(), dropped)).unwrap();
        Box::pin(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            done.send(()).unwrap();
            Err("slow lookup".into())
        })
    }
}

#[tokio::test]
async fn quote_head_shares_budget_between_providers_and_drops_pending_rpc() {
    let (mut parser, path) = rpc_parser(
        "head-dns-budget",
        vec![
            "https://primary.invalid".into(),
            "https://backup.invalid".into(),
        ],
    );
    let (send, mut attempts) = mpsc::unbounded_channel();
    parser.rpc.http = reqwest::Client::builder()
        .no_proxy()
        .dns_resolver(Arc::new(SlowResolver(send)))
        .build()
        .unwrap();
    parser.checked_current(KEY).await.unwrap();
    let health = || parser.baseline_selections[KEY].status().unwrap();
    let before = health();
    let started = Instant::now();
    let error = quote_head(State(parser.clone()), headers("50"), Path(KEY.into()))
        .await
        .unwrap_err();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(error.1 .0["error"], "QUOTE_HEAD_UNAVAILABLE");
    assert!((50..=120).contains(&elapsed), "{elapsed} ms");
    let mut hosts = BTreeSet::new();
    while let Ok((host, mut dropped)) = attempts.try_recv() {
        hosts.insert(host);
        assert_eq!(
            dropped.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
    }
    // A fixed inner deadline would keep the primary busy for the entire budget.
    assert_eq!(
        hosts,
        BTreeSet::from(["primary.invalid".into(), "backup.invalid".into()])
    );
    assert_eq!(health(), before);
    assert!(parser.writers[KEY].try_lock().is_ok());
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
#[ignore = "requires a loopback port, unavailable in the sandbox"]
async fn quote_head_budget_cancels_http_and_allows_next_read() {
    use std::sync::atomic::AtomicBool;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (parser, path) = rpc_parser("head-http-budget", vec![url]);
    let bank = parser.checked_current(KEY).await.unwrap().reference.block;
    let slow = Arc::new(AtomicBool::new(false));
    let delay_slot = slow.clone();
    let (send, mut calls) = mpsc::unbounded_channel();
    let handler = axum::routing::post(move |Json(body): Json<Value>| {
        let bank = bank.clone();
        let delay_slot = delay_slot.clone();
        let send = send.clone();
        async move {
            let result = match body["method"].as_str().unwrap() {
                "getGenesisHash" => json!("localnet"),
                "getSlot" => {
                    if delay_slot.swap(false, Ordering::SeqCst) {
                        let (done, dropped) = oneshot::channel();
                        send.send(dropped).unwrap();
                        tokio::time::sleep(Duration::from_millis(1_500)).await;
                        done.send(()).unwrap();
                    }
                    json!(bank.number_or_slot)
                }
                "getBlock" => json!({
                    "blockhash": bank.hash, "previousBlockhash": bank.parent_hash,
                    "parentSlot": bank.number_or_slot - 1, "blockTime": bank.timestamp_ms / 1000
                }),
                other => panic!("unexpected method {other}"),
            };
            Json(json!({"jsonrpc": "2.0", "id": 1, "result": result}))
        }
    });
    let server = tokio::spawn(async move {
        axum::serve(listener, Router::new().route("/", handler))
            .await
            .unwrap()
    });
    let read = |headers| quote_head(State(parser.clone()), headers, Path(KEY.into()));
    let mut no_budget = headers("250");
    no_budget.remove(BUDGET);
    let Json(warm) = read(no_budget).await.unwrap();
    slow.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let error = read(headers("250")).await.unwrap_err();
    let elapsed = started.elapsed().as_millis();
    assert_eq!(error.1 .0["error"], "QUOTE_HEAD_UNAVAILABLE");
    assert!((250..=370).contains(&elapsed), "{elapsed} ms");
    let delayed = calls.try_recv().unwrap();
    assert!(tokio::time::timeout(Duration::from_millis(200), delayed)
        .await
        .unwrap()
        .is_err());
    let Json(next) = read(headers("250")).await.unwrap();
    assert_eq!(next["observedHead"], warm["observedHead"]);
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    drop(parser);
    std::fs::remove_dir_all(path).unwrap();
}
