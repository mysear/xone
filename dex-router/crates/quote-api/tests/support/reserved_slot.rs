//! Occupy all blocking workers until admission has been observed for both
//! chains. This tests capacity accounting, not unimpeded request latency.
use super::{
    check_release_defaults, enumerate, exhaustive, graph_snapshot, json, measure_http,
    performance_budget_ok, quote_request, replay, three_branches, Api, Body, Request,
};
use axum::body::to_bytes;
use futures_util::FutureExt;
use std::{collections::BTreeSet, sync::mpsc, time::Duration};
use tower::ServiceExt;

const MAIN: &str = "evm:31337";
const PEER: &str = "evm:31338";
const SLOTS: usize = 16;
const PEER_TOTAL: u64 = 47;

async fn check_rejections(api: &Api, chain: usize, process: usize) {
    let response = api
        .handler()
        .oneshot(Request::get("/metrics").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let bytes = to_bytes(response.into_body(), 2 << 20).await.unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    for (scope, count) in [("chain", chain), ("process", process)] {
        let line =
            format!("xone_quote_compute_capacity_rejected_total{{scope=\"{scope}\"}} {count}");
        assert_eq!(text.lines().filter(|sample| *sample == line).count(), 1);
    }
}

async fn wave(from: u8, to: u8, out: bool) {
    let pairs = three_branches();
    let mut paths = Vec::new();
    enumerate(&pairs, from, to, &mut vec![], &mut vec![], &mut paths);
    assert_eq!(paths.len(), 3);
    let symmetric: Vec<_> = pairs.iter().map(|&(_, _, r)| (r, r)).collect();
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "local-three-branch-capacity".into();
    assert_eq!(cfg.config.api.quote_concurrency, SLOTS);
    assert_eq!(cfg.config.api.quote_timeout_ms, 1500);
    let mut peer = cfg
        .config
        .chains
        .iter()
        .find(|c| c.key == MAIN)
        .unwrap()
        .clone();
    peer.key = PEER.into();
    cfg.config.chains.push(peer);
    cfg.config.routing.max_hops = 3;
    cfg.config.routing.max_candidates = 3;
    cfg.config.routing.max_splits = 3;
    cfg.config.routing.split_parts = 4;
    cfg.config.routing.max_allocation_evaluations = Some(1500);
    let api = Api::new(cfg).unwrap();
    let peer_reserves = super::RELATIVE_PRICE;
    for (chain, initial) in [(MAIN, symmetric.as_slice()), (PEER, &peer_reserves[..])] {
        let snapshot = graph_snapshot(&pairs, initial, chain);
        api.replica.install_baseline(snapshot).unwrap();
    }
    let main = api.replica.view(MAIN).unwrap();
    let peer = api.replica.view(PEER).unwrap();
    assert_ne!(main.view_id, peer.view_id);
    let mut workers = Vec::new();
    for _ in 0..SLOTS {
        let (ready, started) = tokio::sync::oneshot::channel();
        let (release, gate) = mpsc::channel();
        let handle = tokio::task::spawn_blocking(move || {
            ready.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(10))
        });
        started.await.unwrap();
        workers.push((release, handle));
    }

    let request = |chain: &str, total| {
        let (uri, mut req) = quote_request(from, to, total, out);
        req["chainKey"] = json!(chain);
        (uri, req)
    };
    let mut pending = Vec::new();
    for (i, chain) in [MAIN, PEER].into_iter().enumerate() {
        let count = if i == 0 { SLOTS - 1 } else { 1 };
        let start = if chain == MAIN { 38 } else { PEER_TOTAL };
        for total in start..start + count as u64 {
            let (uri, req) = request(chain, total);
            let api = &api;
            let mut task = Box::pin(async move { measure_http(api, uri, &req).await });
            assert!(task.as_mut().now_or_never().is_none());
            pending.push((chain, total, task));
        }
        let (uri, overflow) = request(chain, 53);
        let (error, _, status) = measure_http(&api, uri, &overflow)
            .now_or_never()
            .expect("overload should not queue behind the pricing barrier");
        assert_eq!(status, 429, "{error}");
        assert_eq!(error["error"], "RATE_LIMITED");
        check_rejections(&api, 1, i).await;
    }
    assert_eq!(pending.len(), SLOTS);
    for (release, _) in &workers {
        release.send(()).unwrap();
    }
    for (_, worker) in workers {
        worker.await.unwrap().unwrap();
    }

    let mut ids = BTreeSet::new();
    let mut hashes = BTreeSet::new();
    let flow = if from == 31 {
        "sharedPrefix"
    } else {
        "sharedSuffix"
    };
    let mut quotes = Vec::new();
    for (chain, total, task) in pending {
        let (q, _, status) = task.await;
        assert_eq!(status, 200, "{q}");
        let view = if chain == MAIN { &main } else { &peer };
        assert!(view.is_valid());
        assert_eq!(api.replica.view(chain).unwrap().view_id, view.view_id);
        assert_eq!(q["quoteViewId"], view.view_id);
        assert_eq!(q["graphVersion"], view.graph_version);
        assert_eq!(q["snapshotRef"], json!(view.reference));
        assert_eq!(q["chainKey"], chain);
        assert_eq!(q["kind"], request(chain, total).1["kind"]);
        assert!(performance_budget_ok(&q["quality"], flow));
        for (key, seen) in [("quoteId", &mut ids), ("requestHash", &mut hashes)] {
            let value = q[key].as_str().unwrap();
            assert!(!value.is_empty() && seen.insert(value.to_owned()));
        }
        quotes.push((chain, total, q));
    }
    // Keep independent integer enumeration outside the request deadlines.
    let mut matched_amounts = BTreeSet::new();
    for (chain, total, q) in quotes {
        let reserves = if chain == MAIN {
            symmetric.as_slice()
        } else {
            &peer_reserves[..]
        };
        let actual = replay(&q, reserves, &paths, out, total);
        assert_eq!(actual, exhaustive(reserves, &paths, out, total).best);
        if total == PEER_TOTAL {
            matched_amounts.insert(actual);
        }
        println!(
            "{chain} {from}->{to} {} total={total} actual={actual}",
            q["kind"]
        );
    }
    assert_eq!(
        matched_amounts.len(),
        2,
        "same order must price differently across chains"
    );
}

#[test]
#[ignore = "release only, occupy the full compute pool to verify cross-chain admission"]
fn two_chain_three_branch_capacity() {
    check_release_defaults();
    tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(SLOTS)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            for (from, to) in [(31, 35), (35, 31)] {
                for out in [false, true] {
                    wave(from, to, out).await;
                }
            }
        });
}
