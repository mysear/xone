//! A second HTTP request holds the sole SBF permit while the first resumes.
//! Each case has a private launcher, engine, Bank and trigger directory.
use super::{call, gross_pair, make_pair, number};
use crate::same_bank_with_gate;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    fs,
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct Gate {
    witnesses: AtomicUsize,
    compete: Notify,
    resume: Notify,
    directory: std::sync::OnceLock<tempfile::TempDir>,
}

impl Gate {
    pub(crate) fn configure(&self, config: &mut xone_config::ConfigSnapshot) {
        let dir = self
            .directory
            .get_or_init(|| tempfile::tempdir().unwrap())
            .path();
        let manifest = &mut config.config.api.solana_runtime_manifest;
        let path = Path::new(manifest);
        let mut spec: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        let python = path
            .parent()
            .unwrap()
            .join(spec["python_executable"]["path"].as_str().unwrap())
            .canonicalize()
            .unwrap();
        let digest = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
        assert_eq!(
            digest(&fs::read(&python).unwrap()),
            spec["python_executable"]["sha256"]
        );
        spec["runtime_directory"] = json!(path
            .parent()
            .unwrap()
            .join(spec["runtime_directory"].as_str().unwrap())
            .canonicalize()
            .unwrap());

        // The marker is emitted after the real semaphore has been acquired.
        // All inputs, outputs and the original SBF programs pass through unchanged.
        let wrapper = dir.join("launch");
        let script = r#"#!/bin/sh
set -eu
dir=${0%/*}
if [ -f "$dir/arm" ]; then
    mv "$dir/arm" "$dir/held"
    while [ ! -f "$dir/release" ]; do sleep 0.02; done
fi
exec "$dir/python" "$@"
"#;
        fs::write(&wrapper, script).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::{symlink, PermissionsExt};
            symlink(python, dir.join("python")).unwrap();
            fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        }
        spec["concurrency"] = json!(1);
        spec["python_executable"] = json!({"path":wrapper,"sha256":digest(script.as_bytes())});
        let file = dir.join("runtime.json");
        fs::write(&file, serde_json::to_vec(&spec).unwrap()).unwrap();
        *manifest = file.to_str().unwrap().into();
        config.config.routing.split_parts = 4;
    }

    pub(crate) async fn before_witness(&self) {
        if self.witnesses.fetch_add(1, Ordering::SeqCst) == 3 {
            self.compete.notify_one();
            self.resume.notified().await;
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn fast_retains_the_priced_single_during_sbf_contention_then_reprices_on_the_same_bank() {
    for exact_out in [false, true] {
        let (mut bank, second, request) = make_pair(true, exact_out);
        let gate = Arc::new(Gate::default());
        // One extra 200,000 CU leg costs 1,200,000 lamports, above the
        // measured gross advantage of the split in both directions.
        let price = 6_000_000;
        let (api, snapshot, rpc, owner) =
            same_bank_with_gate(&mut bank, Some(second), price, Some(gate.clone())).await;
        let path = if exact_out {
            "/v1/quote-exact-out"
        } else {
            "/v1/quote"
        };
        let other_api = api.clone();
        let mut other_request = request.clone();
        other_request["slippageBps"] = json!(51);
        let dir = gate.directory.get().unwrap().path();
        let busy = call(&api, path, request.clone());
        let contention = async {
            gate.compete.notified().await;
            fs::write(dir.join("arm"), []).unwrap();
            let other = tokio::spawn(async move { call(&other_api, path, other_request).await });
            while !dir.join("held").exists() {
                assert!(
                    !other.is_finished(),
                    "other quote exited before holding the worker"
                );
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            gate.resume.notify_one();
            other
        };
        let (busy, other) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(busy, contention)
        })
        .await
        .expect("fourth candidate must reach the occupied worker");
        fs::write(dir.join("release"), []).unwrap();
        let competing = other.await.unwrap();
        assert_eq!(
            competing["quality"]["costRanking"]["costAdjustmentApplied"],
            true
        );
        let recovered = call(&api, path, request).await;
        for (quote, interrupted) in [(&busy, true), (&recovered, false)] {
            let quality = &quote["quality"];
            let ranking = &quality["costRanking"];
            let selected = &ranking["selectedExecution"];
            assert_eq!(quote["snapshotRef"], json!(snapshot.reference));
            assert_eq!(ranking["costAdjustmentApplied"], true, "{ranking}");
            assert_eq!(ranking["simulationAttempts"], 4);
            let count = ranking["candidateExecutions"].as_object().unwrap().len();
            assert_eq!(count, if interrupted { 3 } else { 4 });
            assert_eq!(ranking["simulationBusyCutoff"] == true, interrupted);
            if interrupted {
                assert_eq!(
                    ranking["unavailableReasons"],
                    json!({"SBF_SIMULATION_BUSY":1})
                );
                assert_eq!(ranking["simulationRetryable"], true);
                assert_eq!(ranking["simulationBudgetExhausted"], true);
                let reasons = quality["budgetReasons"].as_array().unwrap();
                assert!(reasons.contains(&json!("SBF_SIMULATION_BUSY")));
                assert!(reasons.contains(&json!("PRICING_INTERRUPTED")));
                assert!(!reasons.contains(&json!("SIMULATION_LIMIT")));
            }
            let (single, split) = gross_pair(quote, exact_out, price);
            let edge = if exact_out {
                single - split
            } else {
                split - single
            };
            assert!((1..price / 5).contains(&edge));
            assert!(selected.get("routeLegs").is_none());
            assert_eq!(selected["planHash"], quote["planHash"]);
            let fee = 5_000 + price / 5;
            let objective = if exact_out {
                single + fee
            } else {
                single - fee
            };
            assert_eq!(
                number(&quote["feeAdjustedAmount"], "signedAmountAtoms"),
                objective
            );
            eprintln!("exact_out={exact_out} busy={interrupted} priced={count} single={single} split={split} fee={fee} objective={objective}");
        }
        for task in [rpc, owner] {
            task.abort();
            let _ = task.await;
        }
    }
}
