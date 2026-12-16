use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;
use xone_domain::Snapshot;
use xone_observability::now_ms;
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

fn snapshot() -> Snapshot {
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    // The V2 swap witness records the block timestamp in whole seconds.
    bank.reference.block.timestamp_ms = (now_ms() - 5000) / 1000 * 1000;
    bank.pools.truncate(1);
    bank.pools[0].token0 = format!("0x{:040x}", 31);
    bank.pools[0].token1 = format!("0x{:040x}", 32);
    bound_v2_snapshot::bind(&mut bank);
    bank
}

async fn quote(api: &Api, bank: &Snapshot, out: bool, funded: bool, max_age: Option<u64>) -> Value {
    let mut body = json!({
        "chainKey": bank.reference.block.chain_key, "verification":"FAST", "slippageBps":50,
        "sellToken":bank.pools[0].token0, "buyToken":bank.pools[0].token1
    });
    if funded {
        body["caller"] = format!("0x{:040x}", 51).into();
        body["recipient"] = format!("0x{:040x}", 52).into();
    }
    if let Some(max) = max_age {
        body["statePolicy"] = json!({"consistency":"HEAD","maxAgeBlocks":max});
    }
    let start = now_ms();
    let q = if out {
        body["kind"] = "EXACT_OUT".into();
        body["buyAmount"] = "90".into();
        body["maxSellAmount"] = "1000".into();
        api.quote_exact_out(serde_json::from_value(body).unwrap())
            .await
    } else {
        body["kind"] = "EXACT_IN".into();
        body["sellAmount"] = "100".into();
        api.quote(serde_json::from_value(body).unwrap()).await
    }
    .unwrap();
    let timestamp = bank.reference.block.timestamp_ms;
    assert!((start - timestamp..=now_ms() - timestamp).contains(&q["stateAgeMs"].as_u64().unwrap()));
    assert_eq!(q["finality"], "UNKNOWN");
    assert_eq!(q.get("validity").is_some(), funded);
    assert_eq!(q.get("quoteId").is_some(), funded);
    q
}

fn check_reuse(first: &Value, second: &Value) {
    for field in ["quoteId", "requestHash", "planHash", "routes", "validity"] {
        assert_eq!(first[field], second[field], "{field}");
    }
    assert!(second["stateAgeMs"].as_u64().unwrap() > first["stateAgeMs"].as_u64().unwrap());
}

#[tokio::test]
async fn no_owner_observation_is_distinct_from_zero_head_lag() {
    let api = Api::new(xone_config::load("../../config/config-test.yaml", "dex-router").unwrap())
        .unwrap();
    let bank = snapshot();
    api.replica.install_baseline(bank.clone()).unwrap();
    for out in [false, true] {
        for funded in [false, true] {
            let first = quote(&api, &bank, out, funded, None).await;
            for field in ["observedHead", "observedAtMs", "stateAgeBlocks"] {
                assert_eq!(first.get(field), Some(&Value::Null));
            }
            if funded {
                assert_eq!(first["validity"].get("maxBlock"), Some(&Value::Null));
                tokio::time::sleep(Duration::from_millis(2)).await;
                check_reuse(&first, &quote(&api, &bank, out, funded, None).await);
            }
        }
    }
}

#[tokio::test]
async fn cached_head_ages_are_live_but_height_and_expiry_stay_fixed() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut config = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    config.config.journal.source_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let api = Api::new(config).unwrap();
    let bank = snapshot();
    api.replica.install_baseline(bank.clone()).unwrap();
    let lag = Arc::new(AtomicU64::new(0));
    let owner = axum::Router::new().route(
        "/internal/chains/evm:31337/quote-head",
        axum::routing::get({
            let lag = lag.clone();
            let reference = bank.reference.clone();
            move || {
                let reference = reference.clone();
                let offset = lag.load(Ordering::SeqCst);
                async move {
                    let mut head = reference.block.clone();
                    if offset != 0 {
                        head.number_or_slot += offset;
                        head.parent_hash = if offset == 1 {
                            reference.block.hash.clone()
                        } else {
                            format!("0x{:064x}", head.number_or_slot - 1)
                        };
                        head.hash = format!("0x{:064x}", head.number_or_slot);
                    }
                    axum::Json(json!({"snapshotRef":reference,"observedHead":head,"observedAtMs":now_ms()}))
                }
            }
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    for out in [false, true] {
        lag.store(0, Ordering::SeqCst);
        let first = quote(&api, &bank, out, true, Some(1)).await;
        assert_eq!(first["stateAgeBlocks"], 0);
        assert_eq!(
            first["validity"]["maxBlock"],
            bank.reference.block.number_or_slot + 1
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
        lag.store(1, Ordering::SeqCst);
        let second = quote(&api, &bank, out, true, Some(1)).await;
        check_reuse(&first, &second);
        assert_eq!(second["stateAgeBlocks"], 1);
        assert_eq!(
            second["observedHead"]["number_or_slot"],
            first["validity"]["maxBlock"]
        );
        assert!(second["observedAtMs"].as_u64().unwrap() > first["observedAtMs"].as_u64().unwrap());
        let estimate = quote(&api, &bank, out, false, Some(1)).await;
        assert_eq!(estimate["stateAgeBlocks"], 1);
        lag.store(2, Ordering::SeqCst);
        let widest = quote(&api, &bank, out, true, Some(u64::MAX)).await;
        assert_eq!(widest["stateAgeBlocks"], 2);
        assert_eq!(widest["validity"]["maxBlock"], u64::MAX);
    }
    server.abort();
}
