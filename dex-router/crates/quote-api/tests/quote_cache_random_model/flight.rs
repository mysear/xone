//! Barrier-driven quote-flight and snapshot binding checks.
use super::*;
use std::{
    collections::HashSet,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::Barrier;

#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
async fn same_flight_and_commit_keep_snapshot_binding() {
    let (api, app, bank) = setup(5_000);
    let gate = Arc::new(Barrier::new(7));
    let mut old = bank;
    let mut merged_rounds = 0_u64;
    let mut old_refs = 0_u64;
    let mut new_refs = 0_u64;
    for round in 0..40_u64 {
        let mut next = old.clone();
        advance(&mut next, 10_000 + round);
        let out = round % 2 == 1;
        let amount = (1000 + round).to_string();
        let mut bodies = Vec::new();
        for variant in [0_usize, 0, 0, 0, 1, 2] {
            let mut body = model::request(out, variant);
            body[if out { "buyAmount" } else { "sellAmount" }] = amount.clone().into();
            bodies.push(body);
        }
        let search_before = stages(&app).await.0;
        let commit_visible = Arc::new(AtomicBool::new(false));
        let mut tasks = Vec::new();
        for body in bodies {
            let app = app.clone();
            let gate = gate.clone();
            let visible = commit_visible.clone();
            tasks.push(tokio::spawn(async move {
                gate.wait().await;
                let started = now_ms();
                let saw_commit = visible.load(Ordering::Acquire);
                let result = post(&app, &body).await;
                (body, started, saw_commit, result)
            }));
        }
        let api_commit = api.clone();
        let gate_commit = gate.clone();
        let visible = commit_visible.clone();
        let next_for_commit = next.clone();
        let commit_task = tokio::spawn(async move {
            gate_commit.wait().await;
            commit(&api_commit, &next_for_commit);
            visible.store(true, Ordering::Release);
        });
        let mut replies = Vec::new();
        for task in tasks {
            let (body, started, saw_commit, (status, value)) = task.await.unwrap();
            assert_eq!(status, axum::http::StatusCode::OK, "{value}");
            assert!(
                value["snapshotRef"] == serde_json::to_value(&old.reference).unwrap()
                    || value["snapshotRef"] == serde_json::to_value(&next.reference).unwrap()
            );
            if saw_commit {
                assert_eq!(
                    value["snapshotRef"],
                    serde_json::to_value(&next.reference).unwrap()
                );
            }
            assert!(value["snapshotRef"] != serde_json::Value::Null);
            assert!(expiry(&value) > started);
            assert!(expiry(&value) <= now_ms() + 5_000);
            replies.push((body, value, saw_commit));
        }
        commit_task.await.unwrap();
        let search_after = stages(&app).await.0;
        let search_delta = search_after - search_before;

        let old_ref = serde_json::to_value(&old.reference).unwrap();
        let new_ref = serde_json::to_value(&next.reference).unwrap();
        for (body, value, _saw_commit) in &replies {
            let model_bank = if value["snapshotRef"] == old_ref {
                &old
            } else {
                &next
            };
            model::check(model_bank, body, value);
            if value["snapshotRef"] == old_ref {
                old_refs += 1;
            } else {
                new_refs += 1;
            }
        }
        // Four identical requests may straddle the commit. Within each
        // snapshotRef, identical requests must share one published result.
        let mut same_groups = 0_u64;
        for reference in [&old_ref, &new_ref] {
            let same: Vec<_> = replies
                .iter()
                .filter(|(body, value, _)| {
                    body == &replies[0].0 && value["snapshotRef"] == *reference
                })
                .collect();
            if same.len() >= 2 {
                assert!(
                    same.windows(2).all(|pair| {
                        pair[0].1["quoteId"] == pair[1].1["quoteId"]
                            && pair[0].1["validity"]["expiresAtMs"]
                                == pair[1].1["validity"]["expiresAtMs"]
                    }),
                    "same request split across one snapshotRef must be identical"
                );
                same_groups += 1;
            }
        }
        let mut combinations = HashSet::new();
        let mut rebinds = 0_u64;
        for (body, value, saw_commit) in &replies {
            combinations.insert((body.to_string(), value["snapshotRef"].to_string()));
            if !saw_commit && value["snapshotRef"] == new_ref {
                rebinds += 1;
            }
        }
        assert!(
            search_delta <= combinations.len() as u64 + rebinds,
            "searches={search_delta} combinations={} rebinds={rebinds}",
            combinations.len()
        );
        if same_groups > 0 && search_delta < replies.len() as u64 {
            merged_rounds += 1;
        }
        let variants: Vec<_> = replies
            .iter()
            .filter(|(body, _value, _)| body != &replies[0].0)
            .collect();
        for (_body, value, _saw_commit) in variants {
            assert_ne!(value["requestHash"], replies[0].1["requestHash"]);
            if value["snapshotRef"] == replies[0].1["snapshotRef"] {
                assert_ne!(value["quoteId"], replies[0].1["quoteId"]);
            }
        }
        let after_body = model::request(out, 0);
        let (status, after_value) = post(&app, &after_body).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{after_value}");
        model::check(&next, &after_body, &after_value);
        let after_other = model::request(out, 1);
        let (status, after_other_value) = post(&app, &after_other).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{after_other_value}");
        model::check(&next, &after_other, &after_other_value);
        old = next;
    }
    assert!(merged_rounds >= 30, "merged_rounds={merged_rounds}");
    assert!(old_refs >= 5, "old_refs={old_refs}");
    assert!(new_refs >= 5, "new_refs={new_refs}");
}

#[tokio::test]
async fn revoked_cached_quote_is_rejected_instead_of_reused() {
    let (api, app, bank) = setup(5_000);
    let body = model::request(false, 0);
    let first = post(&app, &body).await;
    assert_eq!(first.0, axum::http::StatusCode::OK, "{:?}", first.1);
    model::check(&bank, &body, &first.1);
    api.replica.suspend("evm:31337");
    let (status, value) = post(&app, &body).await;
    assert!(
        status == axum::http::StatusCode::SERVICE_UNAVAILABLE
            || status == axum::http::StatusCode::CONFLICT,
        "{status}: {value}"
    );
    assert!(matches!(
        value["error"].as_str(),
        Some("CHAIN_NOT_READY" | "SNAPSHOT_REORGED")
    ));
}

#[tokio::test]
async fn expired_cached_quote_is_recomputed() {
    let (_api, app, bank) = setup(100);
    let body = model::request(false, 0);
    let (status, first) = post(&app, &body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{first}");
    model::check(&bank, &body, &first);
    let until = expiry(&first);
    while now_ms() <= until {
        tokio::task::yield_now().await;
    }
    let (status, second) = post(&app, &body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{second}");
    model::check(&bank, &body, &second);
    assert_ne!(first["quoteId"], second["quoteId"]);
}

#[tokio::test]
async fn cached_result_is_rebound_after_a_new_committed_view() {
    let (api, app, bank) = setup(5_000);
    let body = model::request(false, 0);
    let (status, first) = post(&app, &body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{first}");
    model::check(&bank, &body, &first);
    let mut next = bank.clone();
    advance(&mut next, 42_424);
    commit(&api, &next);
    let (status, second) = post(&app, &body).await;
    assert_eq!(status, axum::http::StatusCode::OK, "{second}");
    model::check(&next, &body, &second);
    assert_ne!(first["quoteId"], second["quoteId"]);
    assert_ne!(first["snapshotRef"], second["snapshotRef"]);
}
