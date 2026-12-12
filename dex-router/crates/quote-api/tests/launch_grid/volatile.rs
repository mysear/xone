//! Offline derivative of two historical Parser reports, never a live baseline.
use super::{missing_exact_out_state, Check};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, fs};
use xone_domain::Amount;

pub(super) const IDS: [&str; 2] = ["base-aerodrome-v2", "optimism-velodrome-v2"];
// Exact grid_v2_balances.cjs output, including both balanceOf traces and final newline.
const BALANCES_SHA256: &str = "facdcab63e488c1856e18bfb86a6a76a8f8a69790c12aac58dc9d00ef4a4b597";
// Original complete prestate archives pinned by grid_v2.cjs.
const ARCHIVES: [&str; 2] = [
    "7cebc5ad5be98ac816a1feede42825351ce84af2e84b4b95e6fa82fbb5a39798",
    "d461ed5e2c3e698d247107f3814ff1a3cce562b7957cb3e428d093047ced31f3",
];

pub(super) struct Evidence {
    digest: String,
    rows: Vec<Value>,
}

impl Evidence {
    pub(super) fn read() -> Check<Self> {
        let path = env::var_os("XONE_GRID_BALANCES").ok_or("missing XONE_GRID_BALANCES")?;
        let bytes = fs::read(path).map_err(|e| e.to_string())?;
        Self::parse(&bytes)
    }

    fn parse(bytes: &[u8]) -> Check<Self> {
        let digest = hex::encode(Sha256::digest(bytes));
        if digest != BALANCES_SHA256 {
            return Err("archived balance evidence SHA256 mismatch".into());
        }
        let value: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
        let rows = value["rows"].as_array().ok_or("missing balance rows")?;
        if rows.len() != IDS.len()
            || IDS
                .iter()
                .any(|id| !rows.iter().any(|r| r["archive_id"] == *id))
            || value
                .get("errors")
                .is_some_and(|errors| errors != &json!([]))
        {
            return Err("expected exactly two successful archived balance proofs".into());
        }
        Ok(Self {
            digest,
            rows: rows.clone(),
        })
    }

    pub(super) fn derive(&self, id: &str, original: &Value, report_sha256: &str) -> Check<Value> {
        let index = IDS
            .iter()
            .position(|s| *s == id)
            .ok_or("unexpected archive")?;
        let row = self
            .rows
            .iter()
            .find(|r| r["archive_id"] == id)
            .ok_or("missing balance proof")?;
        let pool = &original["pools"][0];
        if missing_exact_out_state(id, pool) != Some("MISSING_RAW_BALANCES")
            || row["archive_sha256"] != ARCHIVES[index]
            || row["report_sha256"] != report_sha256
            || row["block_hash"] != original["reference"]["block"]["hash"]
            || row["pool"] != pool["pool_id"]
            || row["token0"] != pool["token0"]
            || row["token1"] != pool["token1"]
        {
            return Err("balance proof does not match the incomplete archived snapshot".into());
        }
        let mut snapshot = original.clone();
        snapshot["source"] = "local-derived-volatile-balance-replay".into();
        for key in ["online_generation", "journal_seq"] {
            snapshot["reference"][key] = original["reference"][key]
                .as_u64()
                .and_then(|n| n.checked_add(1))
                .ok_or_else(|| format!("invalid original {key}"))?
                .into();
        }
        for key in ["raw_balance0", "raw_balance1"] {
            let raw = row[key]
                .as_str()
                .ok_or_else(|| format!("missing decimal {key}"))?;
            if raw.parse::<Amount>().is_err() {
                return Err(format!("invalid decimal {key}"));
            }
            snapshot["pools"][0]["stable"][key] = row[key].clone();
        }
        Ok(
            json!({"archive_id":id,"original_snapshot_ref":original["reference"],
            "balance_evidence_sha256":self.digest,"balance_evidence":row,"snapshot":snapshot}),
        )
    }
}

#[test]
fn reject_unpinned_balances_with_expected_archive_ids() {
    let forged = json!({"rows": [
        {"archive_id":IDS[0],"archive_sha256":ARCHIVES[0],"raw_balance0":"1","raw_balance1":"2"},
        {"archive_id":IDS[1],"archive_sha256":ARCHIVES[1],"raw_balance0":"3","raw_balance1":"4"}
    ]});
    assert_eq!(
        Evidence::parse(&serde_json::to_vec(&forged).unwrap())
            .err()
            .as_deref(),
        Some("archived balance evidence SHA256 mismatch")
    );
}

#[test]
#[ignore = "requires XONE_GRID_BALANCES from grid_v2_balances.cjs"]
fn reject_one_digit_balance_tampering() {
    let mut bytes = fs::read(env::var_os("XONE_GRID_BALANCES").unwrap()).unwrap();
    Evidence::parse(&bytes).unwrap();
    let key = br#""raw_balance0":""#;
    let index = bytes.windows(key.len()).position(|w| w == key).unwrap() + key.len();
    assert!(bytes[index].is_ascii_digit());
    bytes[index] = if bytes[index] == b'1' { b'2' } else { b'1' };
    assert_eq!(
        Evidence::parse(&bytes).err().as_deref(),
        Some("archived balance evidence SHA256 mismatch")
    );
}

#[test]
fn complete_or_partial_state_cannot_use_missing_state_exception() {
    for key in ["raw_balance0", "raw_balance1"] {
        let mut pool = json!({"stable":{}});
        pool["stable"][key] = "0".into();
        assert_eq!(missing_exact_out_state(IDS[0], &pool), None);
    }
    assert_eq!(
        missing_exact_out_state("ethereum-uniswap-v2", &json!({"v2":{"swap":{}}})),
        None
    );
}
