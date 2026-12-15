//! Lockstep load on a shared HTTP handler. Parse and verify after all waves.
use super::{http_request, json, quote_request, Api, Value};
use axum::body::to_bytes;
use std::collections::{BTreeSet, VecDeque};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::Barrier;
use tower::ServiceExt;

pub(super) struct Response {
    pub request: Value,
    pub quote: Value,
    pub timing: Value,
    pub elapsed_ns: u64,
    pub status: u16,
}

pub(super) async fn measure(api: &Api, cases: &[(usize, u64)], width: usize) -> VecDeque<Response> {
    assert_eq!(api.config.config.api.quote_concurrency, 16);
    let view = api.replica.view("evm:31337").unwrap();
    let handler = api.handler();
    let mut pending = VecDeque::new();
    for &(cap, total) in cases {
        assert_eq!(cap, 3);
        for (from, to) in [(31, 35), (35, 31)] {
            for out in [false, true] {
                let (uri, req) = quote_request(from, to, total, out);
                pending.push_back((http_request(api, uri, &req), req));
            }
        }
    }
    let mut completed = Vec::with_capacity(pending.len());
    let origin = Instant::now();
    while !pending.is_empty() {
        let size = width.min(pending.len());
        let gate = Arc::new(Barrier::new(size));
        let mut tasks = Vec::with_capacity(size);
        for (request, req) in pending.drain(..size) {
            let gate = gate.clone();
            let handler = handler.clone();
            tasks.push(tokio::spawn(async move {
                gate.wait().await;
                let start = origin.elapsed();
                let reply = handler.oneshot(request).await.unwrap();
                let status = reply.status().as_u16();
                let bytes = to_bytes(reply.into_body(), 1 << 20).await.unwrap();
                (req, status, bytes, start, origin.elapsed())
            }));
        }
        // Preserve request order regardless of completion order.
        for task in tasks {
            completed.push(task.await.unwrap());
        }
    }
    let current = api.replica.view("evm:31337").unwrap();
    let unchanged = view.view_id == current.view_id && view.is_valid();
    completed.into_iter().map(|(request,status,bytes,start,finish)| {
        let quote: Value = serde_json::from_slice(&bytes).unwrap();
        let bound = unchanged && quote["quoteViewId"] == view.view_id
            && quote["graphVersion"] == view.graph_version
            && quote["snapshotRef"] == json!(view.reference)
            && quote["kind"] == request["kind"];
        Response {
            elapsed_ns: u64::try_from((finish - start).as_nanos()).unwrap(),
            timing: json!({"start_ns":start.as_nanos(),"finish_ns":finish.as_nanos(),"view_ok":bound}),
            request, quote, status,
        }
    }).collect()
}

fn interval(rows: &[Value]) -> (u64, u64, u64) {
    let starts = rows
        .iter()
        .map(|r| r["timing"]["start_ns"].as_u64().unwrap());
    let ends = rows
        .iter()
        .map(|r| r["timing"]["finish_ns"].as_u64().unwrap());
    let first = starts.clone().min().unwrap();
    let last = ends.clone().max().unwrap();
    (
        first,
        last,
        ends.min().unwrap().saturating_sub(starts.max().unwrap()),
    )
}

pub(super) fn summarize(rows: &[Value], width: usize, stats: &mut Value) {
    let mut requests = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut hashes = BTreeSet::new();
    let mut valid = true;
    for row in rows {
        let q = &row["quote"];
        valid &= row["timing"]["view_ok"] == true
            && requests.insert(row["request"].to_string())
            && q["quoteId"]
                .as_str()
                .is_some_and(|id| !id.is_empty() && ids.insert(id))
            && q["requestHash"]
                .as_str()
                .is_some_and(|h| !h.is_empty() && hashes.insert(h));
    }
    let mut waves = Vec::new();
    for batch in rows.chunks(width) {
        let (start, finish, overlap) = interval(batch);
        waves.push(
            json!({"size":batch.len(),"start_ns":start,"finish_ns":finish,"overlap_ns":overlap}),
        );
    }
    let concurrent = waves.iter().all(|w| w["overlap_ns"] != 0);
    let (start, finish, _) = interval(rows);
    stats["window_ns"] = json!(finish - start);
    stats["waves"] = json!(waves);
    stats["same_view_unique_requests"] = json!(valid);
    stats["passed"] = json!(stats["passed"] == true && valid && concurrent);
}

#[test]
fn touching_requests_are_not_concurrent() {
    let row = |a, b| json!({"timing":{"start_ns":a,"finish_ns":b}});
    assert_eq!(interval(&[row(6, 12), row(1, 6)]), (1, 12, 0));
    assert_eq!(interval(&[row(6, 12), row(1, 8), row(2, 15)]), (1, 15, 2));
}
