//! Request-scoped JSON-RPC observations. No URLs, account keys or payloads are retained.
use serde_json::Value;
use std::{
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc,
    },
    time::Instant,
};

tokio::task_local! {
    pub static ACTIVE: Arc<Counts>;
}

#[derive(Default)]
pub struct Counts {
    pub calls: AtomicU64,
    pub success: AtomicU64,
    pub missing: AtomicU64,
    pub failed: AtomicU64,
    pub cancelled: AtomicU64,
    /// Sum of attempt durations, including overlapping calls.
    pub elapsed_us: AtomicU64,
    /// Account requests via getMultipleAccounts or eth_getProof, including retries.
    pub accounts: AtomicU64,
    pub storage_slots: AtomicU64,
    /// Non-null Solana entries and EVM proof objects returned. Proofs can
    /// attest to absence, so this measures response coverage, not existence.
    pub found_accounts: AtomicU64,
}

enum Read {
    Accounts,
    Proof,
    Other,
}

pub struct Attempt {
    counts: Arc<Counts>,
    read: Read,
    started: Instant,
    finished: bool,
}

/// Start after local admission, before sending. Outside a metered quote the
/// task-local lookup fails and no parameters are inspected.
pub fn start(method: &str, params: &Value) -> Option<Attempt> {
    let counts = ACTIVE.try_with(Arc::clone).ok()?;
    counts.calls.fetch_add(1, Relaxed);
    let read = match method {
        "getMultipleAccounts" => {
            let n = params[0].as_array().map_or(0, Vec::len);
            counts.accounts.fetch_add(n as u64, Relaxed);
            Read::Accounts
        }
        "eth_getProof" => {
            let n = params[1].as_array().map_or(0, Vec::len);
            counts.accounts.fetch_add(1, Relaxed);
            counts.storage_slots.fetch_add(n as u64, Relaxed);
            Read::Proof
        }
        _ => Read::Other,
    };
    Some(Attempt {
        counts,
        read,
        started: Instant::now(),
        finished: false,
    })
}

impl Attempt {
    /// A null RPC result is missing. Transport, envelope and RPC failures
    /// have no result. Later validation of a non-null result is independent.
    pub fn finish(mut self, result: Option<&Value>) {
        let outcome = match result {
            None => &self.counts.failed,
            Some(Value::Null) => &self.counts.missing,
            Some(value) => {
                let found = match self.read {
                    Read::Accounts => value["value"]
                        .as_array()
                        .map_or(0, |a| a.iter().filter(|v| !v.is_null()).count()),
                    Read::Proof => usize::from(value.is_object()),
                    Read::Other => 0,
                };
                if found > 0 {
                    self.counts.found_accounts.fetch_add(found as u64, Relaxed);
                }
                &self.counts.success
            }
        };
        outcome.fetch_add(1, Relaxed);
        self.finished = true;
    }
}

impl Drop for Attempt {
    fn drop(&mut self) {
        if !self.finished {
            self.counts.cancelled.fetch_add(1, Relaxed);
        }
        self.counts.elapsed_us.fetch_add(
            self.started.elapsed().as_micros().min(u64::MAX as u128) as u64,
            Relaxed,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn outcomes_and_reads_are_isolated_by_scope() {
        let counts = Arc::new(Counts::default());
        let nested = Arc::new(Counts::default());
        let proof = json!(["account", ["slot1", "slot2"], "latest"]);
        assert!(start("eth_getProof", &proof).is_none());
        ACTIVE
            .scope(counts.clone(), async {
                start("getMultipleAccounts", &json!([["a", "b", "c"]]))
                    .unwrap()
                    .finish(Some(&json!({"value":[{}, null, {}]})));
                start("eth_getProof", &proof)
                    .unwrap()
                    .finish(Some(&json!({"balance":"0x0"})));
                ACTIVE.sync_scope(nested.clone(), || {
                    start("eth_getProof", &proof).unwrap().finish(None);
                });
                start("getBlock", &json!([]))
                    .unwrap()
                    .finish(Some(&Value::Null));
                start("eth_getProof", &proof).unwrap().finish(None);
                drop(start("getLatestBlockhash", &json!([])));
            })
            .await;
        assert!(start("getBlock", &Value::Null).is_none());
        assert_eq!(counts.calls.load(Relaxed), 5);
        assert_eq!(counts.success.load(Relaxed), 2);
        assert_eq!(counts.missing.load(Relaxed), 1);
        assert_eq!(counts.failed.load(Relaxed), 1);
        assert_eq!(counts.cancelled.load(Relaxed), 1);
        assert_eq!(counts.accounts.load(Relaxed), 5);
        assert_eq!(counts.storage_slots.load(Relaxed), 4);
        assert_eq!(counts.found_accounts.load(Relaxed), 3);
        assert_eq!(nested.calls.load(Relaxed), 1);
        assert_eq!(nested.failed.load(Relaxed), 1);
        assert_eq!(nested.accounts.load(Relaxed), 1);
        assert_eq!(nested.storage_slots.load(Relaxed), 2);
        assert_eq!(nested.found_accounts.load(Relaxed), 0);
    }
}
