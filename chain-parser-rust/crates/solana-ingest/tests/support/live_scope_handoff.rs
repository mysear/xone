//! Native localnet scope change with an optional second Router for paired probes.
//! The validator's own finalized RPC is a consistency check, not an
//! independent mainnet witness.
use super::{snapshot_proof, write_json, Parser, Router, Rpc};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
    time::{Duration, Instant},
};
use xone_config::Chain;
use xone_observability::now_ms;

// Fixture bounds for the local confirmed head versus a finalized Bank.
pub(super) const MAX_AGE_MS: u64 = 90_000;
const MAX_AGE_SLOTS: u64 = 64;

fn measurement_requests(chain: &Chain, strict_head: bool) -> Vec<Value> {
    let mut requests = Vec::new();
    for pool in &chain.pools {
        for (sell, buy) in [(&pool.token0, &pool.token1), (&pool.token1, &pool.token0)] {
            for (path, mut request) in [
                ("/v1/quote", json!({"kind":"EXACT_IN", "sellAmount":"1000"})),
                ("/v1/quote-exact-out", json!({"kind":"EXACT_OUT", "buyAmount":"100", "maxSellAmount":"1000"})),
            ] {
                request["path"] = json!(path);
                request["chainKey"] = json!(chain.key);
                request["sellToken"] = json!(sell);
                request["buyToken"] = json!(buy);
                request["slippageBps"] = json!(50);
                request["verification"] = json!("FAST");
                request["constraints"] = json!({"maxHops":1});
                if strict_head { request["statePolicy"] = policy(); }
                requests.push(request);
            }
        }
    }
    requests
}

async fn send_measurement_with(client: reqwest::Client, url: String, request: Value) -> (u64, u64, u16, Value) {
    let path = request["path"].as_str().unwrap().to_owned();
    let mut body_request = request;
    body_request.as_object_mut().unwrap().remove("path");
    let sent = now_ms();
    let started = Instant::now();
    let response = client.post(format!("{}{path}", url)).json(&body_request).send().await.unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    (sent, started.elapsed().as_millis() as u64, status, body)
}

fn finish_measurement(router: &mut Router, request: &Value, sent: u64, elapsed: u64, status: u16, body: &Value) -> bool {
    router.record_measurement_elapsed("paired", sent, elapsed, status, body);
    if status == 200 {
        assert_eq!(body["kind"], request["kind"]);
        assert_eq!(body["chainKey"], request["chainKey"]);
        if router.strict_head { check_head(&body, sent); }
        router.observe_paired(status, &body, elapsed);
        true
    } else if matches!(status, 409 | 503 | 504) {
        router.observe_paired(status, &body, elapsed);
        false
    } else {
        panic!("unexpected measurement quote: {status} {body}");
    }
}

async fn paired_measurement(router: &mut Router, mut peer: Option<&mut Router>, chain: &Chain) {
    if std::env::var("XONE_LIVE_YELLOWSTONE_MEASURE").as_deref() != Ok("1") { return; }
    let count = std::env::var("XONE_LIVE_YELLOWSTONE_MEASURE_COUNT").ok()
        .and_then(|v| v.parse::<usize>().ok()).unwrap_or(200);
    let requests = measurement_requests(chain, router.strict_head);
    let mut interval = tokio::time::interval(Duration::from_millis(100));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut both = 0usize;
    let mut only_main = 0usize;
    let mut only_peer = 0usize;
    let mut neither = 0usize;
    let has_peer = peer.is_some();
    if peer.is_some() {
        let mut pending = Vec::with_capacity(count);
        for index in 0..count {
            interval.tick().await;
            let request = requests[index % requests.len()].clone();
            let peer = peer.as_deref_mut().unwrap();
            let main_client = router.client.clone();
            let main_url = router.url.clone();
            let peer_client = peer.client.clone();
            let peer_url = peer.url.clone();
            let main_request = request.clone();
            let peer_request = request.clone();
            let pair = if index % 2 == 0 {
                tokio::spawn(async move {
                    tokio::join!(send_measurement_with(main_client, main_url, main_request), send_measurement_with(peer_client, peer_url, peer_request))
                })
            } else {
                tokio::spawn(async move {
                    let (peer_result, main_result) = tokio::join!(send_measurement_with(peer_client, peer_url, peer_request), send_measurement_with(main_client, main_url, main_request));
                    (main_result, peer_result)
                })
            };
            pending.push((request, pair));
        }
        for (request, pair) in pending {
            let (main_result, peer_result) = pair.await.unwrap();
            let main_ok = finish_measurement(router, &request, main_result.0, main_result.1, main_result.2, &main_result.3);
            let peer = peer.as_deref_mut().unwrap();
            let peer_ok = finish_measurement(peer, &request, peer_result.0, peer_result.1, peer_result.2, &peer_result.3);
            match (main_ok, peer_ok) { (true, true) => both += 1, (true, false) => only_main += 1, (false, true) => only_peer += 1, (false, false) => neither += 1 }
        }
    } else {
        let mut pending = Vec::with_capacity(count);
        for index in 0..count {
            interval.tick().await;
            let request = requests[index % requests.len()].clone();
            let task_request = request.clone();
            pending.push((request, tokio::spawn(send_measurement_with(router.client.clone(), router.url.clone(), task_request))));
        }
        for (request, task) in pending {
            let result = task.await.unwrap();
            let _ = finish_measurement(router, &request, result.0, result.1, result.2, &result.3);
        }
    }
    router.report_paired();
    if let Some(peer) = peer { peer.report_paired(); }
    if has_peer { eprintln!("measure paired results both_success={both} only_main={only_main} only_control={only_peer} both_failed={neither}"); }
}

pub(super) fn policy() -> Value {
    json!({"consistency":"HEAD", "maxAgeBlocks":MAX_AGE_SLOTS})
}

pub(super) fn check_head(body: &Value, sent: u64) -> Value {
    let received = now_ms();
    let bank = &body["snapshotRef"]["block"];
    let head = &body["observedHead"];
    let observed = body["observedAtMs"].as_u64().unwrap();
    let timestamp = bank["timestamp_ms"].as_u64().unwrap();
    let age = body["stateAgeMs"].as_u64().unwrap();
    let slots = head["number_or_slot"].as_u64().unwrap()
        .checked_sub(bank["number_or_slot"].as_u64().unwrap()).unwrap();
    assert_eq!(body["statePolicy"], policy());
    assert_eq!(body["finality"], "UNKNOWN");
    assert_eq!(head["chain_key"], bank["chain_key"]);
    assert_eq!(body["stateAgeBlocks"], slots);
    assert!(slots <= MAX_AGE_SLOTS && age <= MAX_AGE_MS);
    assert!((sent..=received).contains(&observed));
    assert!((observed.saturating_sub(timestamp)..=received.saturating_sub(timestamp)).contains(&age));
    assert!((timestamp..=observed + 30_000).contains(&head["timestamp_ms"].as_u64().unwrap()));
    if slots == 0 {
        assert_eq!(bank, head);
    }
    json!({"sent_ms":sent, "received_ms":received})
}

pub(super) fn check_unavailable(body: &Value) {
    assert!(matches!(body["error"].as_str(), Some("QUOTE_HEAD_UNAVAILABLE" | "CHAIN_NOT_READY")), "{body}");
    assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
}

// Repeat the first single-hop quote with only the slot limit changed.
// A watermark is diagnostic, so discard the pair if publication raced us.
pub(super) async fn zero_slot_probe(router: &mut Router, request: &Value, accepted: &Value) -> Option<Value> {
    if accepted["stateAgeBlocks"] == 0 {
        return None;
    }
    let mut tight = request.clone();
    tight["statePolicy"]["maxAgeBlocks"] = json!(0);
    let sent = now_ms();
    let started = Instant::now();
    let response = router.client.post(format!("{}/v1/quote", router.url))
        .json(&tight).send().await.unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    router.record_measurement("zero_slot", sent, started, status, &body);
    let received = now_ms();
    match status {
        504 if super::measure_mode() && super::budget_exhausted(status, &body) => {
            assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
            return None;
        }
        503 if body["error"] == "STATE_TOO_OLD" => {}
        503 => {
            check_unavailable(&body);
            return None;
        }
        409 => {
            super::record_conflict(&body, "zero_slot", &mut BTreeMap::new());
            return None;
        }
        _ => panic!("unexpected zero-slot result: {status} {body}"),
    }
    assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
    assert_eq!(body["chainKey"], request["chainKey"]);
    let watermark = &body["stateWatermark"];
    let reference = &accepted["snapshotRef"];
    let block = &reference["block"];
    if watermark["journalSeq"] != reference["journal_seq"].to_string() {
        return None;
    }
    assert_eq!(watermark["numberOrSlot"], block["number_or_slot"].to_string());
    assert_eq!(watermark["blockHash"], block["hash"]);
    assert_eq!(watermark["timestampMs"], block["timestamp_ms"].to_string());
    assert_eq!(watermark["canonicalEpoch"], reference["canonical_epoch"].to_string());
    assert_eq!(watermark["onlineGeneration"], reference["online_generation"].to_string());
    assert!(received.saturating_sub(block["timestamp_ms"].as_u64().unwrap()) <= MAX_AGE_MS);
    Some(json!({"request":tight, "http_status":status, "response":body,
                "sent_ms":sent, "received_ms":received}))
}

pub(super) fn check_advance(previous: &Value, next: &Value) {
    for key in [
        "scope_hash",
        "canonical_epoch",
        "writer_epoch",
        "owner_assignment_version",
    ] {
        assert_eq!(previous[key], next[key], "{key}");
    }
    assert_eq!(previous["block"]["chain_key"], next["block"]["chain_key"]);
    if previous["journal_seq"] == next["journal_seq"] {
        assert_eq!(previous, next);
    } else {
        assert!(previous["journal_seq"].as_u64().unwrap() < next["journal_seq"].as_u64().unwrap());
        assert!(
            previous["online_generation"].as_u64().unwrap()
                < next["online_generation"].as_u64().unwrap()
        );
    }
}

// Re-read the confirmed headers outside the timed interval. The journal
// independently binds each snapshot to its committed pool state.
async fn verify_heads(output: &Path, rpc: &Rpc, chain: &Chain, samples: &[Value]) {
    let mut headers = BTreeMap::<u64, Value>::new();
    let mut rows = samples.to_vec();
    for file in ["before-quotes.json", "after-quotes.json"] {
        rows.extend(serde_json::from_slice::<Vec<Value>>(&fs::read(output.join(file)).unwrap()).unwrap());
    }
    for row in rows.iter().filter(|row| row["http_status"] == 200) {
        let head = &row["response"]["observedHead"];
        let slot = head["number_or_slot"].as_u64().unwrap();
        if let std::collections::btree_map::Entry::Vacant(entry) = headers.entry(slot) {
            let header = rpc.call(&chain.rpc_urls[0], "getBlock", json!([slot, {
                "commitment":"confirmed", "transactionDetails":"none", "rewards":false,
                "maxSupportedTransactionVersion":0
            }])).await.unwrap();
            entry.insert(header);
        }
        let header = &headers[&slot];
        assert_eq!(header["blockhash"], head["hash"]);
        assert_eq!(header["previousBlockhash"], head["parent_hash"]);
        assert_eq!(header["blockTime"].as_u64().unwrap() * 1000, head["timestamp_ms"]);
    }
    write_json(&output.join("confirmed-heads.json"), &headers);
}

async fn demand(
    parser: &Parser,
    rpc: &Rpc,
    base: &str,
    id: &str,
    reference: &Value,
    expected: u16,
) -> Value {
    let chain = reference["block"]["chain_key"].as_str().unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        let mut current = reference.clone();
        loop {
            if expected != 409 {
                let phase = parser.stream_status(chain).unwrap();
                if phase.phase != "LIVE" || !phase.session_committed {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                let response = rpc
                    .http
                    .get(format!("{base}/baseline"))
                    .send()
                    .await
                    .unwrap();
                if response.status() == 503 {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    continue;
                }
                let snapshot: Value = response.error_for_status().unwrap().json().await.unwrap();
                check_advance(&current, &snapshot["reference"]);
                current = snapshot["reference"].clone();
            }
            let generation = &current["online_generation"];
            let response = rpc
                .http
                .post(format!("{base}/ensure-pool-scope"))
                .json(&json!({"pool_ids":[id], "expected_online_generation":generation}))
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let body: Value = response.json().await.unwrap();
            if status == 429 && body["error"] == "CHAIN_ACTOR_BUSY" {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            if (expected != 409
                && status == 409
                && body["error"] == "POOL_SCOPE_GENERATION_CHANGED")
                || (expected == 200 && status == 503 && body["error"] == "POOL_SCOPE_NOT_READY")
            {
                tokio::time::sleep(Duration::from_millis(25)).await;
                continue;
            }
            assert_eq!(status, expected, "scope request: {body}");
            if expected == 200 {
                assert_eq!(body["snapshot_ref"], current);
            }
            return body;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("scope request timed out: {:?}", parser.stream_status(chain)))
}

async fn quotes(router: &mut Router, url: &str, chain: &Chain, snapshot: &Value) -> Vec<Value> {
    let reference = &snapshot["reference"];
    // Wait for the new scope once, then reject every regressing 200 response,
    // even if the normal retry loop would have skipped that quotation.
    router.scope_floor = Some(
        tokio::time::timeout(
            Duration::from_secs(if super::measure_mode() { 180 } else { 30 }),
            async {
            loop {
                if let Ok(response) = router
                    .client
                    .get(format!("{}/v1/quote-options", router.url))
                    .send()
                    .await
                {
                    let options: Value = response.error_for_status().unwrap().json().await.unwrap();
                    let state = &options["chains"][0];
                    let view = &state["snapshotRef"];
                    if state["ready"] == true
                        && view["journal_seq"]
                            .as_u64()
                            .is_some_and(|n| n >= reference["journal_seq"].as_u64().unwrap())
                    {
                        check_advance(reference, view);
                        break view.clone();
                    }
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Router did not observe requested scope"),
    );
    let rows = router
        .check_quotes(url, chain, Some(reference["journal_seq"].as_u64().unwrap()))
        .await;
    // Both directions and both amount modes for each pool and the CPMM/Orca route.
    assert_eq!(rows.len(), 4 * (chain.pools.len() + 1));
    for row in &rows {
        let quoted = &row["response"]["snapshotRef"];
        check_advance(reference, quoted);
        assert_eq!(
            row["owner_snapshot"]["pools"].as_array().unwrap().len(),
            chain.pools.len()
        );
    }
    rows
}

// The first and last failed samples bound the observed run. They do not
// establish continuous downtime between requests.
fn availability(rows: &[Value], key: &str) -> Value {
    let mut runs = Vec::new();
    let mut failed = 0;
    let mut first = None;
    for (index, row) in rows.iter().enumerate() {
        if row[key] == false {
            failed += 1;
            first.get_or_insert(index);
        }
        if row[key] == true || index + 1 == rows.len() {
            if let Some(start) = first.take() {
                let end = if row[key] == true { index - 1 } else { index };
                runs.push(
                    json!({"first_ms":rows[start]["elapsed_ms"],"last_ms":rows[end]["elapsed_ms"],
                                 "samples":end-start+1}),
                );
            }
        }
    }
    json!({"failed":failed,"samples":rows.len(),"failure_runs":runs})
}

async fn probe(router: &mut Router, request: &Value, row: &mut Value, stream: impl Fn() -> Value) {
    row["before_options"] = stream();
    let options_start = Instant::now();
    let options: Value = router
        .client
        .get(format!("{}/v1/quote-options", router.url))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    row["options_ms"] = json!(options_start.elapsed().as_millis());
    let state = &options["chains"][0];
    row["router_ready"] = json!(state["ready"].as_bool().unwrap());
    row["router_ref"] = state["snapshotRef"].clone();
    row["before_quote"] = stream();
    let sent = now_ms();
    let start = Instant::now();
    let response = router
        .client
        .post(format!("{}/v1/quote", router.url))
        .json(request)
        .send()
        .await
        .unwrap();
    let status = response.status().as_u16();
    let body: Value = response.json().await.unwrap();
    router.record_measurement("prewarm", sent, start, status, &body);
    row["quote_ms"] = json!(start.elapsed().as_millis());
    row["after_quote"] = stream();
    match status {
        200 => {
            if router.strict_head {
                row["timing"] = check_head(&body, sent);
            }
            assert_eq!(body["estimateOnly"], true);
            assert_eq!(body["kind"], "EXACT_IN");
            assert_eq!(body["chainKey"], request["chainKey"]);
        }
        409 => super::record_conflict(&body, "prewarm", &mut BTreeMap::new()),
        504 if super::measure_mode() && super::budget_exhausted(status, &body) => {
            assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
        }
        503 if super::measure_mode() && body["error"] == "STATE_TOO_OLD" => {
            assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
        }
        503 if router.strict_head => check_unavailable(&body),
        503 => {
            assert_eq!(body["error"], "CHAIN_NOT_READY");
            assert!(body.get("routes").is_none() && body.get("snapshotRef").is_none());
        }
        _ => panic!("unexpected prewarm quote: {status} {body}"),
    }
    row["http_status"] = json!(status);
    row["quoted"] = json!(status == 200);
    row["response"] = body;
}

// Fetch the bounded journal pages after the transition, outside the timed
// sampling loop. Each successful observation must name its own real commit.
async fn verify_probes(
    router: &Router,
    base: &str,
    chain: &Chain,
    rows: &[Value],
    floor: &Value,
    previous: &Value,
    promoted: &Value,
    output: &Path,
) {
    let mut after = floor["journal_seq"].as_u64().unwrap() - 1;
    let mut records = BTreeMap::new();
    let mut old_slots = BTreeSet::new();
    let mut last = floor;
    let pool = &chain.pools[0];
    let route = super::ExpectedRoute {
        sell: &pool.token0,
        buy: &pool.token1,
        pools: &[pool.id.as_str()],
        exact_in: "1816",
        target_buy: "100",
        exact_out: "52",
    };
    for row in rows {
        let quote = &row["response"];
        for (role, reference) in [
            ("parser_ready", &row["parser_ref"]),
            ("router_ready", &row["router_ref"]),
            ("quoted", &quote["snapshotRef"]),
        ] {
            if row[role] != true {
                continue;
            }
            let seq = reference["journal_seq"].as_u64().unwrap();
            let old = seq <= previous["journal_seq"].as_u64().unwrap();
            if old {
                check_advance(reference, previous);
            } else {
                check_advance(promoted, reference);
            }
            // Parser and Router progress independently. The Parser sequence
            // was checked during sampling and can lead the Router.
            if role != "parser_ready" {
                if last["scope_hash"] == previous["scope_hash"] && !old {
                    check_advance(last, previous);
                } else {
                    check_advance(last, reference);
                }
                last = reference;
            }
            while seq > after {
                let page: Vec<xone_domain::Record> = router
                    .client
                    .get(format!("{base}/journal?after={after}"))
                    .send()
                    .await
                    .unwrap()
                    .error_for_status()
                    .unwrap()
                    .json()
                    .await
                    .unwrap();
                assert!(
                    !page.is_empty(),
                    "{role}: empty journal page after {after}, target {seq}"
                );
                for record in page {
                    let next = record.reference.journal_seq;
                    assert!(
                        next > after,
                        "{role}: journal cursor stalled or regressed from {after} to {next}, target {seq}"
                    );
                    assert_eq!(
                        next,
                        after + 1,
                        "{role}: journal gap after {after}, received {next}, target {seq}"
                    );
                    after = next;
                    records.insert(after, record);
                }
            }
            let owner = records.get(&seq).unwrap_or_else(|| {
                panic!("{role}: journal missing sequence {seq} at cursor {after}")
            });
            assert_eq!(owner.kind, "ONLINE_BASELINE_COMMIT");
            owner.validate_payload().unwrap();
            assert_eq!(json!(owner.reference), *reference);
            assert_eq!(owner.pools.len(), if old { 2 } else { 3 });
            if role == "quoted" {
                route.check_path(quote, &owner.pools, false);
                if old {
                    old_slots.insert(reference["block"]["number_or_slot"].as_u64().unwrap());
                }
            }
        }
    }
    write_json(&output.join("prewarm-owner.json"), &records);
    if !super::measure_mode() {
        assert!(
            old_slots.len() >= 2,
            "no old-scope quote progress: {old_slots:?}"
        );
    }
}

#[derive(serde::Serialize)]
struct PhaseSample {
    elapsed_us: u64,
    phase: Option<String>,
    received_bank_slot: Option<u64>,
    complete_bank_slot: Option<u64>,
    published_bank_slot: Option<u64>,
}

fn phase_trace(
    parser: &Parser,
    chain: &str,
    start: Instant,
) -> (
    std::sync::mpsc::Sender<()>,
    std::thread::JoinHandle<Vec<PhaseSample>>,
) {
    let parser = parser.clone();
    let chain = chain.to_owned();
    let sample = move || {
        let status = parser.stream_status(&chain).ok();
        PhaseSample {
            elapsed_us: start.elapsed().as_micros() as u64,
            received_bank_slot: status.as_ref().and_then(|s| s.received_bank_slot),
            complete_bank_slot: status.as_ref().and_then(|s| s.complete_bank_slot),
            published_bank_slot: status.as_ref().and_then(|s| s.published_bank_slot),
            phase: status.map(|s| s.phase),
        }
    };
    let (stop, rx) = std::sync::mpsc::channel();
    let first = sample();
    // A dedicated sampler observes stalls on the async workers. Skip missed
    // ticks instead of backfilling them with the latest status.
    let thread = std::thread::spawn(move || {
        let mut samples = Vec::with_capacity(28_000);
        samples.push(first);
        while samples.len() < 28_000 {
            let next = (samples.last().unwrap().elapsed_us / 5_000 + 1) * 5_000;
            let delay = Duration::from_micros(next).saturating_sub(start.elapsed());
            match rx.recv_timeout(delay) {
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => samples.push(sample()),
                _ => break,
            }
        }
        samples
    });
    (stop, thread)
}

pub(super) async fn check(
    output: &Path,
    chain: &Chain,
    parser: &Parser,
    url: &str,
    rpc: &Rpc,
    router: &mut Router,
    before: &Value,
) {
    let base = format!("{url}/internal/chains/{}", chain.key);
    let mut initial = chain.clone();
    let extra = initial.pools.pop().unwrap();
    let old = &before["reference"];
    assert_eq!(before["pools"].as_array().unwrap().len(), 2);
    assert!(before["pools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|p| p["pool_id"] != extra.id));
    write_json(&output.join("before.json"), before);
    let control_dir = output.join("control");
    let mut control = std::env::var_os("XONE_LIVE_YELLOWSTONE_CONTROL_ROUTER").map(|binary| {
        fs::create_dir(&control_dir).unwrap();
        let peer = Router::start_with_policy(Path::new(&binary), &control_dir, url, chain, router.strict_head);
        assert_ne!(router.url, peer.url);
        let file = fs::File::create_new(output.join("prewarm-control.jsonl")).unwrap();
        (peer, file, Vec::<Value>::new())
    });
    let initial_rows = if let Some((peer, _, _)) = &mut control {
        let (primary, secondary) = tokio::join!(
            quotes(router, url, &initial, before),
            quotes(peer, url, &initial, before)
        );
        write_json(&control_dir.join("before-quotes.json"), &secondary);
        primary
    } else {
        quotes(router, url, &initial, before).await
    };
    write_json(&output.join("before-quotes.json"), &initial_rows);
    let request = &initial_rows[0]["request"];
    let floor = router.scope_floor.clone().unwrap();
    let start = Instant::now();
    let trace = (std::env::var("XONE_LIVE_YELLOWSTONE_PHASE_TRACE").as_deref() == Ok("1"))
        .then(|| phase_trace(parser, &chain.key, start));

    // The initial Bank cannot attest the CLMM accounts. Requesting them must
    // register demand but may not return a proof from that smaller snapshot.
    let pending = demand(parser, rpc, &base, &extra.id, old, 503).await;
    let pending_ms = start.elapsed().as_millis();
    assert_eq!(pending["error"], "POOL_SCOPE_STREAM_RECOVERY_PENDING");
    write_json(&output.join("pending.json"), &pending);
    let cursor = old["journal_seq"].as_u64().unwrap();
    let mut rows = Vec::new();
    let mut parser_errors = BTreeMap::<String, usize>::new();
    let mut samples = fs::File::create_new(output.join("prewarm.jsonl")).unwrap();
    let mut last_parser = old.clone();
    // Bound each request with local observations only. A phase change can
    // still occur between observations. Never infer readiness from them.
    let stream = || {
        let Ok(s) = parser.stream_status(&chain.key) else {
            return Value::Null;
        };
        json!({
            "elapsed_ms": start.elapsed().as_millis(),
            "phase": s.phase,
            "wal_generation": s.wal_generation,
            "session_committed": s.session_committed,
            "captured_cursor": s.captured_cursor,
            "committed_cursor": s.committed_cursor,
            "received_bank_slot": s.received_bank_slot,
            "complete_bank_slot": s.complete_bank_slot,
            "published_bank_slot": s.published_bank_slot,
        })
    };
    let after = tokio::time::timeout(Duration::from_secs(if super::measure_mode() { 300 } else { 120 }), async {
        let mut interval = tokio::time::interval(Duration::from_millis(500));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let mut row = json!({"elapsed_ms":start.elapsed().as_millis()});
            row["before_baseline"] = stream();
            let baseline_start = Instant::now();
            let response = rpc
                .http
                .get(format!("{base}/baseline"))
                .send()
                .await
                .unwrap();
            let status = response.status().as_u16();
            let snapshot: Value = response.json().await.unwrap();
            row["baseline_ms"] = json!(baseline_start.elapsed().as_millis());
            row["after_baseline"] = stream();
            row["parser_status"] = json!(status);
            row["parser_ready"] = json!(status == 200);
            if status == 200 {
                if snapshot["reference"]["scope_hash"] != old["scope_hash"] {
                    return snapshot;
                }
                assert_eq!(snapshot["pools"].as_array().unwrap().len(), 2);
                check_advance(&last_parser, &snapshot["reference"]);
                last_parser = snapshot["reference"].clone();
                row["parser_ref"] = last_parser.clone();
            } else {
                write_json(
                    &output.join("last-parser-failure.json"),
                    &json!({
                        "sample":row, "response":snapshot
                    }),
                );
                assert_eq!(status, 503, "{snapshot}");
                // During replacement the owner's commit may no longer name
                // a ready attempt. This is a failed read, never readiness.
                assert!(
                    matches!(
                        snapshot["error"].as_str(),
                        Some(
                            "CHAIN_NOT_READY"
                                | "SCOPE_COMMIT_ATTEMPT_CHANGED"
                                | "STREAM_OWNER_EVIDENCE_CHANGED"
                                | "SCOPE_READY_REFERENCE_CHANGED"
                        )
                    ),
                    "{snapshot}"
                );
                *parser_errors
                    .entry(snapshot["error"].as_str().unwrap().to_owned())
                    .or_default() += 1;
                row["parser_error"] = snapshot;
            }
            // Keep all completed samples even if a later HTTP request,
            // invariant or the overall handoff deadline fails.
            use std::io::Write;
            if let Some((peer, file, secondary)) = &mut control {
                // Share one Parser observation and start both Router probes
                // on this same tick, with independent request timings.
                let mut other = row.clone();
                tokio::join!(
                    probe(router, request, &mut row, &stream),
                    probe(peer, request, &mut other, &stream)
                );
                writeln!(file, "{other}").unwrap();
                secondary.push(other);
            } else {
                probe(router, request, &mut row, &stream).await;
            }
            writeln!(samples, "{row}").unwrap();
            rows.push(row);
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "scope expansion timed out: {:?}",
            parser.stream_status(&chain.key)
        )
    });
    let promoted_ms = start.elapsed().as_millis();
    let trace = trace.map(|(stop, thread)| {
        drop(stop);
        thread
    });
    write_json(
        &output.join("prewarm.json"),
        &json!({
            "pending_ms":pending_ms, "first_expanded_baseline_ms":promoted_ms,
            "request":request, "parser":availability(&rows,"parser_ready"),
            "parser_errors":parser_errors,
            "router":availability(&rows,"router_ready"),"quotes":availability(&rows,"quoted"),
            "samples":rows
        }),
    );
    write_json(&output.join("after.json"), &after);
    assert_eq!(after["pools"].as_array().unwrap().len(), 3);
    let current = &after["reference"];
    let stale = demand(parser, rpc, &base, &extra.id, old, 409).await;
    assert_eq!(stale["error"], "POOL_SCOPE_GENERATION_CHANGED");
    write_json(&output.join("stale.json"), &stale);
    let ready = demand(parser, rpc, &base, &extra.id, current, 200).await;
    let ready_ms = start.elapsed().as_millis();
    assert_eq!(ready["strict_historical_bank_proof"], true);
    check_advance(current, &ready["snapshot_ref"]);
    write_json(&output.join("ready.json"), &ready);
    // More ordinary Banks may have been published between the initial
    // quotes and the transition. Verify the exact committed pair.
    let body = rpc
        .http
        .get(format!("{base}/scope-handoff?after={cursor}"))
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .bytes()
        .await
        .unwrap();
    fs::write(output.join("handoff.json"), &body).unwrap();
    let pair: Value = serde_json::from_slice(&body).unwrap();
    let observations = pair["observations"]
        .as_array()
        .expect("no witnessed handoff");
    let records = pair["journal"].as_array().unwrap();
    assert_eq!((observations.len(), records.len()), (2, 2));
    let previous = &observations[0]["snapshot_ref"];
    let promoted = &observations[1]["snapshot_ref"];
    check_advance(old, previous);
    check_advance(&last_parser, previous);
    check_advance(promoted, current);
    assert!(
        promoted["online_generation"].as_u64().unwrap()
            > previous["online_generation"].as_u64().unwrap()
    );
    assert_eq!(
        previous["journal_seq"].as_u64().unwrap() + 1,
        promoted["journal_seq"].as_u64().unwrap()
    );
    assert_eq!(previous["canonical_epoch"], promoted["canonical_epoch"]);
    assert_eq!(previous["block"]["hash"], promoted["block"]["parent_hash"]);
    assert_eq!(before["history_gaps"], after["history_gaps"]);
    let origin = &observations[0]["owner_source"];
    let next = &observations[1]["owner_source"];
    assert_ne!(origin["session_id"], next["session_id"]);
    assert_eq!(&next["scope_transition"]["previous"], previous);
    assert_eq!(
        next["scope_transition"]["previous_manifest_sha256"],
        origin["manifest_sha256"]
    );
    let mut blocks = Vec::new();
    for (index, (reference, expected)) in
        [(old, &initial), (current, chain)].into_iter().enumerate()
    {
        let row = &records[index];
        let r = &row["reference"];
        let source = &observations[index]["owner_source"];
        assert_eq!(r, &observations[index]["snapshot_ref"]);
        assert_eq!(r["scope_hash"], reference["scope_hash"]);
        assert_eq!(row["kind"], "ONLINE_BASELINE_COMMIT");
        assert_eq!(
            row["payload_hash"],
            xone_domain::hash(&row["pools"]).unwrap()
        );
        let pools = row["pools"].as_array().unwrap();
        assert_eq!(pools.len(), expected.pools.len());
        for pool in &expected.pools {
            assert!(pools
                .iter()
                .any(|p| p["pool_id"] == pool.id && p["protocol"] == pool.protocol));
        }
        let slot = r["block"]["number_or_slot"].as_u64().unwrap();
        let filename = format!(
            "{}-{slot}-{}.json",
            source["session_id"].as_str().unwrap(),
            source["bank_id"].as_u64().unwrap()
        );
        let bytes = fs::read(output.join("manifests").join(filename)).unwrap();
        let bank: super::BankManifest = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(xone_domain::hash(&bank).unwrap(), source["manifest_sha256"]);
        assert_eq!(bank.bank.slot, slot);
        assert_eq!(bank.bank.blockhash, r["block"]["hash"]);
        assert_eq!(bank.genesis_hash, chain.genesis_hash);
        assert_eq!(source["finalized_witness"]["slot"], slot);
        let block = rpc
            .call(
                &chain.rpc_urls[0],
                "getBlock",
                json!([slot, {
                    "commitment":"finalized", "transactionDetails":"none", "rewards":false,
                }]),
            )
            .await
            .unwrap();
        assert_eq!(block["blockhash"], bank.bank.blockhash);
        assert_eq!(block["previousBlockhash"], bank.parent.blockhash);
        assert_eq!(block["parentSlot"], bank.parent.slot);
        let witness = &source["finalized_witness"];
        assert_eq!(witness["parent_slot"], block["parentSlot"]);
        assert_eq!(witness["blockhash"], block["blockhash"]);
        assert_eq!(witness["previous_blockhash"], block["previousBlockhash"]);
        assert_eq!(
            witness["source_sha256"],
            hex::encode(Sha256::digest(chain.rpc_urls[0].as_bytes()))
        );
        blocks.push(block);
    }
    write_json(&output.join("handoff-rpc.json"), &blocks);
    snapshot_proof(&after, &output.join("manifests"));
    write_json(
        &output.join("after-quotes.json"),
        &quotes(router, url, chain, &after).await,
    );
    write_json(
        &output.join("timing.json"),
        &json!({
            "pending_ms":pending_ms,"first_expanded_baseline_ms":promoted_ms,
            "ready_ms":ready_ms,"quotes_complete_ms":start.elapsed().as_millis()
        }),
    );
    if let Some(thread) = trace {
        let samples = thread.join().unwrap();
        let path = output.join("phase-trace.json");
        fs::write(path, serde_json::to_vec(&samples).unwrap()).unwrap();
    }
    verify_probes(
        router, &base, chain, &rows, &floor, previous, promoted, output,
    )
    .await;
    if let Some((mut peer, _, secondary)) = control {
        assert_eq!(rows.len(), secondary.len());
        write_json(
            &control_dir.join("prewarm.json"),
            &json!({
                "pending_ms":pending_ms, "first_expanded_baseline_ms":promoted_ms,
                "request":request, "parser":availability(&secondary,"parser_ready"),
                "parser_errors":parser_errors,
                "router":availability(&secondary,"router_ready"),
                "quotes":availability(&secondary,"quoted"),"samples":secondary
            }),
        );
        verify_probes(
            &peer,
            &base,
            chain,
            &secondary,
            peer.scope_floor.as_ref().unwrap(),
            previous,
            promoted,
            &control_dir,
        )
        .await;
        write_json(
            &control_dir.join("after-quotes.json"),
            &quotes(&mut peer, url, chain, &after).await,
        );
        paired_measurement(router, Some(&mut peer), chain).await;
        if peer.strict_head {
            verify_heads(&control_dir, rpc, chain, &secondary).await;
        }
    } else {
        paired_measurement(router, None, chain).await;
    }
    if router.strict_head {
        verify_heads(output, rpc, chain, &rows).await;
    }
}
