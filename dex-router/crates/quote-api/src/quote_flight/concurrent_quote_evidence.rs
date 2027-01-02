use super::*;
use axum::{body::Body, http::Request, response::Response};
use futures_util::FutureExt;
use tower::ServiceExt;

fn fixture(exact_out: bool) -> (Api, &'static str, Value, u64) {
    let (mut config, bank, mut body) = cache_gc::tests::direct_v2_fixture();
    config.token = "publication-test".into();
    config.config.api.quote_concurrency = 1;
    let api = Api::new(config).unwrap();
    let timestamp = bank.reference.block.timestamp_ms;
    api.replica.install_baseline(bank).unwrap();
    let path = if exact_out {
        "/v1/quote-exact-out"
    } else {
        body["kind"] = "EXACT_IN".into();
        body["sellAmount"] = body["buyAmount"].clone();
        body.as_object_mut().unwrap().remove("buyAmount");
        body.as_object_mut().unwrap().remove("maxSellAmount");
        "/v1/quote"
    };
    (api, path, body, timestamp)
}

async fn send(api: &Api, request: axum::http::request::Builder, body: Body) -> Value {
    let request = request
        .header("authorization", format!("Bearer {}", api.config.token))
        .header("content-type", "application/json")
        .body(body)
        .unwrap();
    let response: Response = api.handler().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(status, StatusCode::OK, "{value}");
    value
}

async fn evidence(api: &Api, id: &str) -> Value {
    let path = format!("/internal/quotes/{id}/evidence");
    send(api, Request::get(path), Body::empty()).await
}

#[test]
fn queued_http_followers_refresh_age_without_republishing_either_direction() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap()
        .block_on(async {
            for exact_out in [false, true] {
                let (api, path, body, timestamp) = fixture(exact_out);
                let quote = || {
                    Box::pin(send(
                        &api,
                        Request::post(path),
                        Body::from(body.to_string()),
                    ))
                };
                // Hold the sole blocking worker before scheduling the leader.
                // On panic, dropping release also unblocks the runtime.
                let (release, gate) = std::sync::mpsc::channel::<()>();
                let (started, ready) = tokio::sync::oneshot::channel();
                let worker = tokio::task::spawn_blocking(move || {
                    let _ = started.send(());
                    let _ = gate.recv();
                });
                ready.await.unwrap();
                let mut leader = quote();
                assert!(leader.as_mut().now_or_never().is_none());
                assert_eq!(api.permits.available_permits(), 0);
                let mut followers = (0..4).map(|_| quote()).collect::<Vec<_>>();
                for follower in &mut followers {
                    assert!(follower.as_mut().now_or_never().is_none());
                }
                let flights = &api.flights[body["chainKey"].as_str().unwrap()];
                {
                    let active = flights.0.lock().unwrap();
                    assert_eq!(active.len(), 1);
                    assert_eq!(
                        active.values().next().unwrap().strong_count(),
                        1 + followers.len()
                    );
                }
                release.send(()).unwrap();
                worker.await.unwrap();
                let published = leader.await;
                let id = published["quoteId"].as_str().unwrap();
                let original = evidence(&api, id).await;
                assert_eq!(original["quote"], published);
                // No computation can be admitted now. Each queued FAST
                // request must re-read the cache and check its own age.
                let _capacity = api.permits.clone().try_acquire_owned().unwrap();
                let age = published["stateAgeMs"].as_u64().unwrap();
                tokio::time::timeout(Duration::from_secs(1), async {
                    while now_ms().saturating_sub(timestamp) <= age {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("clock did not advance");
                for follower in followers {
                    let mut hit = follower.await;
                    assert!(hit["stateAgeMs"].as_u64().unwrap() > age);
                    hit["stateAgeMs"] = age.into();
                    assert_eq!(hit, published);
                    assert_eq!(evidence(&api, id).await, original);
                }
                assert!(flights.0.lock().unwrap().is_empty());
            }
        });
}

#[tokio::test]
async fn recomputed_id_cannot_replace_prior_observation_at_publication() {
    for exact_out in [false, true] {
        let (api, path, body, _) = fixture(exact_out);
        let first = send(&api, Request::post(path), Body::from(body.to_string())).await;
        let id = first["quoteId"].as_str().unwrap();
        let original = evidence(&api, id).await;
        assert_eq!(original["quote"], first);
        // Model a non-reusable recomputation with the exact same plan and
        // expiry tick. Change the observation and rederive the ID, rather
        // than relying on two workers finishing within the same millisecond.
        macro_rules! republish {
            ($cache:expr) => {{
                let cache = $cache.lock().unwrap();
                let mut next = cache[id].clone();
                let q = Arc::make_mut(&mut next.response);
                q["stateAgeMs"] = (first["stateAgeMs"].as_u64().unwrap() + 1).into();
                q["quality"]["costRanking"]["quoteCachePolicy"] =
                    "RESIMULATE_MESSAGE_AT_CURRENT_BANK".into();
                assert!(!state_policy::can_reuse_quote(q));
                let identity = json!({"request_hash":q["requestHash"],"expires":next.expires,
                    "plan_hash":q["planHash"]});
                let key = quote_verification::quote_id(identity, q).unwrap();
                assert_eq!(key, id);
                cache_gc::insert_quote(
                    cache, key, next, api.quote_cache_capacity(), body["chainKey"].as_str().unwrap(), false,
                    |entry| (&entry.view.reference.block.chain_key, entry.expires),
                ).err().expect("same ID must not overwrite prior evidence")
            }};
        }
        let error = if exact_out {
            republish!(api.exact_out_cache)
        } else {
            republish!(api.cache)
        };
        let response = failure(error);
        assert_eq!(response.status, StatusCode::CONFLICT);
        assert_eq!(response.body["error"], "QUOTE_EVIDENCE_CONFLICT");
        assert_eq!(evidence(&api, id).await, original);
    }
}
