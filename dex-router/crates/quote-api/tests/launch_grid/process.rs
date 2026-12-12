//! Consume only process-produced baselines for the five incomplete archives.
//! The VM comparison separately pins the original reports and expected states.
use super::{load, pairs, volatile, Check};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    env, fs,
    path::{Path, PathBuf},
};

pub(super) struct Reports {
    pub root: PathBuf,
    pub cases: BTreeMap<String, Value>,
    fields_sha256: String,
}

impl Reports {
    pub(super) fn read() -> Check<Self> {
        let root = PathBuf::from(
            env::var_os("XONE_GRID_PROCESS_REPORTS").ok_or("missing process reports")?,
        );
        let manifest = load(&root.join("manifest.json"))?;
        let cases = inventory(&manifest)?;
        let fields = fs::read(root.join("parser-fields.json")).map_err(|e| e.to_string())?;
        let fields_sha256 = hex::encode(Sha256::digest(fields));
        if manifest["parser_fields_sha256"] != fields_sha256 {
            return Err("process fields changed after replay".into());
        }
        Ok(Self {
            root,
            cases,
            fields_sha256,
        })
    }

    pub(super) fn check(
        &self,
        directory: &Path,
        id: &str,
        bytes: &[u8],
        report: &Value,
    ) -> Check<()> {
        let old = fs::read(directory.join(id).join("report.json")).map_err(|e| e.to_string())?;
        let original: Value = serde_json::from_slice(&old).map_err(|e| e.to_string())?;
        let body = &report["parser_baseline"]["body"];
        let parent = &original["parser_baseline"]["body"];
        if self.cases[id]["report_sha256"] != hex::encode(Sha256::digest(bytes))
            || report["original_report_sha256"] != hex::encode(Sha256::digest(&old))
            || report["parser_fields_sha256"] != self.fields_sha256
            || report["process_exit_codes"] != json!([0, 0])
            || report["binary_source_changed"] != json!({"parser":false,"router":false})
            || report["unrecorded_rpc_requests"] != json!([])
            || report["network_requests_during_process_replay"] != 0
            || report["fixed_H"] != original["fixed_H"]
            || report["quote_request"] != original["quote_request"]
            || body["source"] != "CURRENT_CHAIN_STATE"
            || body["source"] != parent["source"]
            || body["reference"]["block"] != parent["reference"]["block"]
            || body["reference"]["scope_hash"] != parent["reference"]["scope_hash"]
            || report["process_exact_out"].as_array().map(Vec::len) != Some(2)
        {
            return Err("inconsistent normal-process evidence".into());
        }
        Ok(())
    }
}

fn inventory(manifest: &Value) -> Check<BTreeMap<String, Value>> {
    let mut cases = BTreeMap::new();
    for case in manifest["cases"]
        .as_array()
        .ok_or("missing process cases")?
    {
        let id = case["id"].as_str().ok_or("missing process id")?;
        let passed = case["passed"].as_bool().ok_or("missing process status")?;
        if !(volatile::IDS.contains(&id) || pairs::IDS.contains(&id))
            || cases.insert(id.to_owned(), case.clone()).is_some()
            || (passed && (!case["error"].is_null() || !case["report_sha256"].is_string()))
            || (!passed
                && (!case["report_sha256"].is_null()
                    || !case["error"]
                        .as_str()
                        .is_some_and(|e| e.starts_with("GRID_PROCESS_MISSING:"))))
        {
            return Err("invalid process case".into());
        }
    }
    if manifest["schema_version"] != 1
        || cases.len() != volatile::IDS.len() + pairs::IDS.len()
        || manifest["passed"] != cases.values().all(|case| case["passed"] == true)
    {
        return Err("inconsistent process inventory".into());
    }
    Ok(cases)
}

#[test]
fn partial_inventory_cannot_hide_or_relabel_failed_deployments() {
    let mut rows: Vec<_> = pairs::IDS
        .into_iter()
        .chain(volatile::IDS)
        .map(|id| json!({"id":id,"passed":false,"error":"GRID_PROCESS_MISSING:proof"}))
        .collect();
    rows[4] = json!({"id":volatile::IDS[1],"passed":true,"report_sha256":"digest"});
    let mut manifest = json!({"schema_version":1,"passed":false,"cases":rows});
    assert_eq!(inventory(&manifest).unwrap().len(), 5);
    manifest["passed"] = true.into();
    assert!(inventory(&manifest).is_err());
    manifest["passed"] = false.into();
    manifest["cases"][0]["error"] = "GRID_PROCESS_TIMEOUT".into();
    assert!(inventory(&manifest).is_err());
    manifest["cases"][0] = manifest["cases"][1].clone();
    assert!(inventory(&manifest).is_err());
    manifest["cases"].as_array_mut().unwrap().pop();
    assert!(inventory(&manifest).is_err());
}
