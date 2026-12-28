//! Funded HTTP quotes against a replica driven solely by this test's journal.
use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    Router,
};
use serde_json::Value;
use std::{cell::Cell, time::Duration};
use tower::ServiceExt;
use xone_config::TenantPolicy;
use xone_domain::Snapshot;
use xone_observability::now_ms;
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;
#[path = "quote_cache_random_model/flight.rs"]
mod flight;
#[path = "quote_cache_random_model/model.rs"]
mod model;
tokio::task_local! {
    static EXPIRED_RETRIES: Cell<usize>;
}
use model::request;

const CHAIN: &str = "evm:31337";
const TTL: u64 = 600;
const TENANT: &str = "cache-model-allowed-credential-0001";
const DENIED: &str = "cache-model-wrong-source-credential-0001";
const CAPACITY: usize = 8;

fn setup(ttl: u64) -> (Api, Router, Snapshot) {
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.token = "cache-model-operator-credential-0001".into();
    config.config.api.auth_token = config.token.clone();
    let bank = model::baseline();
    let routing = &mut config.config.routing;
    routing.max_hops = 2;
    routing.max_candidates = 4;
    routing.max_expansions = 100;
    routing.max_splits = 1;
    routing.split_parts = 1;
    routing.quote_ttl_ms = ttl;
    // Each direction has its own cache. The process quota sets cache size,
    // while the tenant's independent HTTP quota permits a long trace.
    assert_eq!(config.config.chains.len(), 2);
    let http = &mut config.config.api;
    http.requests_per_minute = (CAPACITY * 2) as u64;
    for (token, source) in [(TENANT, bank.source.as_str()), (DENIED, "OTHER_SOURCE")] {
        http.tenants.insert(
            token.into(),
            TenantPolicy {
                auth_token: token.into(),
                allowed_chains: vec![CHAIN.into()],
                allowed_sources: vec![source.into()],
                allowed_liquidity_sources: vec!["local-amm".into()],
                allowed_modes: vec!["EXACT_IN".into(), "EXACT_OUT".into()],
                allowed_verifications: vec!["FAST".into()],
                quote_requests_per_minute: 10_000,
                quote_mode_requests_per_minute: None,
                simulation_requests_per_minute: 1,
            },
        );
    }
    let api = Api::new(config).unwrap();
    api.replica.install_baseline(bank.clone()).unwrap();
    let app = api.handler();
    (api, app, bank)
}

async fn send(app: &Router, body: &Value, token: &str) -> (StatusCode, Value) {
    let endpoint = if body["kind"] == "EXACT_IN" {
        "/v1/quote"
    } else {
        "/v1/quote-exact-out"
    };
    let req = Request::post(endpoint)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 1_000_000).await.unwrap();
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn post(app: &Router, body: &Value) -> (StatusCode, Value) {
    send(app, body, TENANT).await
}

fn expiry(q: &Value) -> u64 {
    q["validity"]["expiresAtMs"].as_u64().unwrap()
}

fn check(bank: &Snapshot, body: &Value, q: &Value, started: u64, received: u64, ttl: u64) {
    let expires = expiry(q);
    assert!(expires > started, "{body} => {q}");
    assert!(expires <= received + ttl, "{body} => {q}");
    model::check(bank, body, q);
}

async fn checked(app: &Router, bank: &Snapshot, body: &Value) -> Value {
    let started = now_ms();
    let (mut status, mut q) = post(app, body).await;
    // A slow debug worker may cross a short quote TTL. Retry the same request
    // once when the service correctly reports that boundary.
    if status == StatusCode::CONFLICT && q["error"] == "QUOTE_EXPIRED" {
        EXPIRED_RETRIES
            .try_with(|count| count.set(count.get() + 1))
            .ok();
        (status, q) = post(app, body).await;
    }
    assert_eq!(status, StatusCode::OK, "{body} => {q}");
    let received = now_ms();
    check(bank, body, &q, started, received, TTL);
    q
}

// Search is entered only for actual pricing. Queue includes both dispatched
// workers and requests waiting for their turn in an existing flight.
async fn stages(app: &Router) -> (u64, u64) {
    let req = Request::get("/metrics").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(req).await.unwrap();
    let bytes = to_bytes(response.into_body(), 2_000_000).await.unwrap();
    let text = std::str::from_utf8(&bytes).unwrap();
    let count = |stage| {
        let prefix = format!(
            "xone_quote_stage_duration_seconds_count{{verification=\"FAST\",stage=\"{stage}\"}} "
        );
        text.split_once(&prefix)
            .unwrap()
            .1
            .lines()
            .next()
            .unwrap()
            .parse()
            .unwrap()
    };
    (count("search"), count("queue"))
}

fn apply(api: &Api, bank: &Snapshot, kind: &str) {
    api.replica
        .apply_journal(
            kind.into(),
            bank.reference.clone(),
            bank.pools.clone(),
            None,
        )
        .unwrap();
}

fn revoke(api: &Api, bank: &mut Snapshot) {
    bank.reference.journal_seq += 1;
    apply(api, bank, "ONLINE_SCOPE_REVOKED");
}

fn commit(api: &Api, bank: &Snapshot) {
    apply(api, bank, "BLOCK_COMMIT");
}

fn child(bank: &mut Snapshot) {
    let r = &mut bank.reference;
    r.journal_seq += 1;
    r.block.number_or_slot += 1;
    r.block.parent_hash = std::mem::replace(&mut r.block.hash, format!("0x{:064x}", r.journal_seq));
}

fn advance(bank: &mut Snapshot, salt: u64) {
    child(bank);
    let next = 700_000 + salt % 800_000;
    let reserve = &mut bank.pools[0].reserve1;
    let changed = if reserve.to_string() == next.to_string() {
        next + 1
    } else {
        next
    };
    *reserve = changed.to_string().parse().unwrap();
    bound_v2_snapshot::bind(bank);
}

fn replace_child(api: &Api, bank: &mut Snapshot, same: bool, salt: u64) {
    // The current head is branch A. A reorg barrier keeps its block while the
    // replacement commit publishes branch B at the same height with a new
    // hash. This follows the replica reorg protocol.
    let branch_a = bank.clone();
    bank.reference.journal_seq += 1;
    bank.reference.canonical_epoch += 1;
    apply(api, bank, "REORG_BEGIN");
    let mut branch_b = bank.clone();
    branch_b.reference.journal_seq += 1;
    branch_b.reference.block.parent_hash = branch_a.reference.block.parent_hash.clone();
    branch_b.reference.block.hash = format!("0x{:064x}", salt);
    branch_b.pools = branch_a.pools.clone();
    if !same {
        branch_b.pools[0].reserve1 = (700_000 + salt % 800_000).to_string().parse().unwrap();
    }
    bound_v2_snapshot::bind(&mut branch_b);
    apply(api, &branch_b, "REORG_COMMIT");
    assert_eq!(
        branch_b.reference.block.number_or_slot,
        branch_a.reference.block.number_or_slot
    );
    assert_ne!(branch_b.reference.block.hash, branch_a.reference.block.hash);
    assert_eq!(
        branch_b.pools[0].reserve1 == branch_a.pools[0].reserve1,
        same
    );
    *bank = branch_b;
}

fn restore(api: &Api, bank: &mut Snapshot) {
    bank.reference.online_generation += 1;
    bank.reference.journal_seq += 1;
    bound_v2_snapshot::bind(bank);
    api.replica.install_baseline(bank.clone()).unwrap();
}

struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    ExactIn,
    ExactOut,
    Repeat,
    Parameter,
    Changed,
    Empty,
    Unrelated,
    Fork,
    SameReserves,
    Revoke,
    Scope,
    Expire,
    Evict,
}

#[derive(Default, Debug)]
struct Counts {
    hits: usize,
    blocks: usize,
    forks: usize,
    generations: usize,
    expired: usize,
    evicted: usize,
    rejected: usize,
    added: usize,
    removed: usize,
}

async fn run_inner(seed: u64) {
    use Action::*;
    let (api, app, mut bank) = setup(TTL);
    let mut rng = Random(seed);
    let mut counts = Counts::default();
    let mut steps = 0;
    for round in 0..25 {
        // Stratified shuffle guarantees every transition, even for one seed.
        let mut actions = [ExactIn; 40];
        actions[20..].fill(ExactOut);
        actions[14..26].copy_from_slice(&[
            Repeat,
            Parameter,
            Changed,
            Empty,
            Unrelated,
            Fork,
            SameReserves,
            Revoke,
            Scope,
            Scope,
            Expire,
            Evict,
        ]);
        for i in (1..actions.len()).rev() {
            actions.swap(i, rng.next() as usize % (i + 1));
        }
        for action in actions {
            steps += 1;
            let out = match action {
                ExactIn => false,
                ExactOut => true,
                _ => rng.next() & 1 == 1,
            };
            // Keep ordinary actions on a hot key. Parameter actions deliberately
            // vary two fields to exercise request-key separation.
            let request_variant = 0;
            let mut body = request(out, request_variant);
            if action == Evict {
                body[if out { "buyAmount" } else { "sellAmount" }] =
                    (16_000 + round).to_string().into();
            }
            let parent = bank.clone();
            if matches!(action, Fork | SameReserves) {
                advance(&mut bank, rng.next());
                commit(&api, &bank);
            }
            let old = checked(&app, &bank, &body).await;
            match action {
                ExactIn | ExactOut => continue,
                Parameter => {
                    let left_variant = 1 + (rng.next() as usize % 8);
                    let mut right_variant = 1 + (rng.next() as usize % 8);
                    if right_variant == left_variant {
                        right_variant = if right_variant == 8 {
                            1
                        } else {
                            right_variant + 1
                        };
                    }
                    let left = checked(&app, &bank, &request(out, left_variant)).await;
                    let right = checked(&app, &bank, &request(out, right_variant)).await;
                    assert_ne!(left_variant, right_variant);
                    assert_ne!(left["requestHash"], right["requestHash"]);
                    assert_ne!(left["quoteId"], right["quoteId"]);
                    assert_ne!(left["requestHash"], old["requestHash"]);
                    assert_ne!(right["requestHash"], old["requestHash"]);
                    continue;
                }
                Repeat => {
                    let (status, error) = send(&app, &body, DENIED).await;
                    assert_eq!(status, StatusCode::FORBIDDEN);
                    assert_eq!(error["error"], "TENANT_POLICY_DENIED");
                }
                Changed => {
                    advance(&mut bank, rng.next());
                    commit(&api, &bank);
                }
                Empty | Unrelated => {
                    child(&mut bank);
                    if action == Unrelated {
                        bank.pools[3].reserve0 = (2_000_000 + round).to_string().parse().unwrap();
                    }
                    bound_v2_snapshot::bind(&mut bank);
                    commit(&api, &bank);
                }
                Fork | SameReserves => {
                    replace_child(&api, &mut bank, action == SameReserves, rng.next());
                }
                Revoke => {
                    revoke(&api, &mut bank);
                    let (status, error) = post(&app, &body).await;
                    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
                    assert_eq!(error["error"], "CHAIN_NOT_READY");
                    counts.rejected += 1;
                    restore(&api, &mut bank);
                }
                Scope => {
                    model::toggle_scope(&mut bank);
                    restore(&api, &mut bank);
                    assert_ne!(parent.reference.scope_hash, bank.reference.scope_hash);
                    if bank.pools.len() > parent.pools.len() {
                        counts.added += 1;
                    } else {
                        counts.removed += 1;
                    }
                }
                Expire => {
                    // Wait past the published deadline so this action proves expiry-driven recomputation.
                    while let Some(delay) = expiry(&old).checked_sub(now_ms()) {
                        tokio::time::sleep(Duration::from_millis(delay + 1)).await;
                    }
                }
                Evict => {
                    // requests_per_minute is 16 and there are two chains, so the per-chain
                    // cache capacity is 16 / 2 = 8. Fill one more than that capacity.
                    let fills = (0..=CAPACITY).map(|i| {
                        let app = app.clone();
                        let bank = bank.clone();
                        async move {
                            let mut fill = request(out, 3);
                            fill[if out { "buyAmount" } else { "sellAmount" }] =
                                (10_000 + round * CAPACITY + i).to_string().into();
                            checked(&app, &bank, &fill).await;
                        }
                    });
                    futures_util::future::join_all(fills).await;
                }
            }

            // Sample the real search counter for the first eight occurrences of
            // each category per seed. Four seeds provide at least 32 samples.
            let sample = match action {
                Repeat => counts.hits < 8,
                Changed | Empty | Unrelated => counts.blocks < 8,
                Fork | SameReserves => counts.forks < 8,
                Revoke => counts.generations < 8,
                Expire => counts.expired < 8,
                Evict => counts.evicted < 8,
                _ => false,
            };
            let before = if sample {
                Some(stages(&app).await.0)
            } else {
                None
            };
            let start = now_ms();
            let new = checked(&app, &bank, &body).await;
            let reusable = expiry(&old) > now_ms() + TTL / 2;
            let searches = if let Some(before) = before {
                stages(&app).await.0 - before
            } else {
                1
            };
            if action == Repeat && old["quoteId"] == new["quoteId"] {
                assert_eq!(old["validity"], new["validity"]);
                if sample {
                    assert_eq!(searches, 0);
                    counts.hits += 1;
                }
                continue;
            }
            if sample {
                assert!(searches >= 1, "seed {seed:x} step {steps} {action:?}");
            }
            assert_ne!(old["quoteId"], new["quoteId"]);
            assert!(expiry(&new) > start);
            if matches!(action, Evict | Expire | Repeat) {
                assert_eq!(old["requestHash"], new["requestHash"]);
            } else {
                assert_ne!(old["requestHash"], new["requestHash"]);
            }
            // An expired entry cannot prove a block miss or capacity eviction.
            match action {
                Expire if sample => counts.expired += 1,
                Evict if sample && searches == 1 => counts.evicted += 1,
                Repeat if sample => assert!(!reusable),
                Changed | Empty | Unrelated if sample && reusable => counts.blocks += 1,
                Fork | SameReserves if sample && reusable => counts.forks += 1,
                Revoke if sample && reusable => counts.generations += 1,
                _ => (),
            }
        }
    }
    assert_eq!(steps, 1000);
    assert!(counts.added >= 8 && counts.removed >= 8 && counts.rejected >= 8);
    let retries = EXPIRED_RETRIES.with(|count| count.get());
    // Each round has one Parameter action with two extra requests and one
    // Evict action with nine fill requests. Count every real quote attempt.
    let total_requests = steps + 25 * 2 + 25 * (CAPACITY + 1);
    assert!(
        retries * 20 <= total_requests,
        "seed {seed:x} had {retries} QUOTE_EXPIRED retries over {total_requests} requests"
    );
    eprintln!("seed {seed:x}: {steps} steps, retries={retries}, {counts:?}");
    for observed in [
        counts.hits,
        counts.blocks,
        counts.forks,
        counts.generations,
        counts.expired,
        counts.evicted,
    ] {
        assert!(observed >= 8, "seed {seed:x} {counts:?}");
    }
}

async fn run(seed: u64) {
    EXPIRED_RETRIES.scope(Cell::new(0), run_inner(seed)).await;
}

#[tokio::test]
async fn random_quote_cache_model() {
    // Independent replicas and quotas. Overlap the four seeds' wall-clock waits
    // on one current-thread runtime without sharing action choices or counters.
    futures_util::future::join_all([0x519c, 0x77aa, 0x832d, 0xb37f].map(run)).await;
}
