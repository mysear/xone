use serde_json::Value;
use xone_observability::now_ms;

pub fn assert_response_age(quote: &Value, requested_ms: u64) {
    let timestamp = quote["snapshotRef"]["block"]["timestamp_ms"]
        .as_u64()
        .unwrap();
    let age = quote["stateAgeMs"].as_u64().unwrap();
    assert!(age >= requested_ms.saturating_sub(timestamp));
    assert!(age <= now_ms().saturating_sub(timestamp));
}

/// These requests omit statePolicy. Only the age of the pinned snapshot can change.
pub fn assert_cached_quote(original: &Value, mut cached: Value, requested_ms: u64) {
    assert_response_age(&cached, requested_ms);
    assert!(cached["stateAgeMs"].as_u64().unwrap() >= original["stateAgeMs"].as_u64().unwrap());
    assert_eq!(cached["finality"], "UNKNOWN");
    for key in ["observedHead", "observedAtMs", "stateAgeBlocks"] {
        assert_eq!(cached.get(key), Some(&Value::Null));
    }
    assert_eq!(cached["validity"].get("maxBlock"), Some(&Value::Null));
    cached["stateAgeMs"] = original["stateAgeMs"].clone();
    assert_eq!(&cached, original);
}
