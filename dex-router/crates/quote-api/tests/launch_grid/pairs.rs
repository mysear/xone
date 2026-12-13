//! Offline derivatives of reserve-only snapshots with same-block Pair.swap state.
use super::{derivative, missing_exact_out_state, Check};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, fs};
use xone_domain::{hash, v2_swap};

pub(super) const IDS: [&str; 3] = [
    "ethereum-uniswap-v2",
    "ethereum-uniswap-v2-dai-weth",
    "bsc-pancake-v2",
];
// Entire grid_v2_balances.cjs --pairs output, including traces and report digests.
const PAIRS_SHA256: &str = "0519adab043eeab79fdfa101bc1755e08ca5fba703e3c9c25af42cb40dad4ad4";
const REPLAY_SHA256: &str = "1d1ff1e384b61f4a24965ff5496f877b323ce5f097bb24fa7368c8c3b7454255";

fn parse(bytes: &[u8]) -> Check<Value> {
    let replay = hex::encode(Sha256::digest(bytes)) != PAIRS_SHA256;
    if replay && super::normalized_proof_digest(bytes, IDS.len()).as_deref() != Some(REPLAY_SHA256)
    {
        return Err("archived pair evidence SHA256 mismatch".into());
    }
    let data: Value = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let rows = data["rows"].as_array().ok_or("missing pair rows")?;
    if rows.len() != IDS.len()
        || rows
            .iter()
            .zip(IDS)
            .any(|(row, id)| row["archive_id"] != id)
    {
        return Err("unexpected pair inventory".into());
    }
    if replay {
        super::verify_replayed_reports(&data, &IDS)?;
    }
    Ok(data)
}

pub(super) fn derive(id: &str, original: &Value, report_sha256: &str) -> Check<Value> {
    let path = env::var_os("XONE_GRID_PAIRS").ok_or("missing XONE_GRID_PAIRS")?;
    let bytes = fs::read(path).map_err(|e| e.to_string())?;
    let data = parse(&bytes)?;
    let index = IDS
        .iter()
        .position(|s| *s == id)
        .ok_or("unexpected pair archive")?;
    let row = &data["rows"][index];
    let pool = &original["pools"][0];
    let swap = &row["swap"];
    if missing_exact_out_state(id, pool) != Some("MISSING_V2_SWAP_STATE")
        || row["report_sha256"] != report_sha256
        || row["block_hash"] != original["reference"]["block"]["hash"]
        || row["pool"] != pool["pool_id"]
        || ["token0", "token1", "reserve0", "reserve1"]
            .iter()
            .any(|&k| row[k] != pool[k])
        || ["factory", "code_sha256"]
            .iter()
            .any(|&k| row[k] != pool["v2"][k])
        || ["raw_balance0", "raw_balance1"]
            .iter()
            .any(|&k| row[k] != swap[k])
        || swap["unlocked"] != true
    {
        return Err("pair proof does not match archived reserve snapshot".into());
    }
    let mut snapshot = derivative(original, "local-derived-v2-swap-replay")?;
    snapshot["pools"][0]["v2"]["swap"] = swap.clone();
    if pool["protocol"] == "uniswap-v2" {
        snapshot["pools"][0]["protocol"] = v2_swap::PROFILE.into();
        snapshot["pools"][0]["adapter_version"] = v2_swap::ADAPTER.into();
        snapshot["reference"]["adapter_set_hash"] =
            hash(&[v2_swap::ADAPTER]).map_err(|e| e.0)?.into();
    }
    Ok(
        json!({"archive_id":id,"original_snapshot_ref":original["reference"],
        "pair_evidence_sha256":hex::encode(Sha256::digest(&bytes)),"pair_evidence":row,"snapshot":snapshot}),
    )
}

#[test]
fn reject_unpinned_pairs_even_with_matching_ids() {
    let forged = json!({"rows": IDS.map(|id| json!({"archive_id": id, "swap":{"unlocked":true}}))});
    assert_eq!(
        parse(&serde_json::to_vec(&forged).unwrap()).unwrap_err(),
        "archived pair evidence SHA256 mismatch"
    );
}

#[test]
#[ignore = "requires XONE_GRID_PAIRS from grid_v2_balances.cjs --pairs"]
fn reject_changed_cumulative_price() {
    let mut bytes = fs::read(env::var_os("XONE_GRID_PAIRS").unwrap()).unwrap();
    parse(&bytes).unwrap();
    let key = br#""price0_cumulative_last":""#;
    let index = bytes.windows(key.len()).position(|w| w == key).unwrap() + key.len();
    assert!(bytes[index].is_ascii_digit());
    bytes[index] = if bytes[index] == b'1' { b'2' } else { b'1' };
    assert_eq!(
        parse(&bytes).unwrap_err(),
        "archived pair evidence SHA256 mismatch"
    );
}
