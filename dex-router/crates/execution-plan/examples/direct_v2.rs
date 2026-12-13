//! Export the committed grid plans to the offline DirectV2Swap VM driver.
#[path = "direct_v2/replay.rs"]
mod replay;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, env, error::Error, fs, path::Path};
use xone_domain::Snapshot;
use xone_execution_plan::{
    direct_v2::{bind, Executor},
    ordered_v2::SplitPlan,
};

const IDS: [&str; 3] = [
    "bsc-pancake-v2",
    "base-aerodrome-v2",
    "optimism-velodrome-v2",
];

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = env::args().collect();
    let [_, grid, reports, target, code_sha256, extra @ ..] = args.as_slice() else {
        return Err("expected grid.json reports_dir executor executor_code_sha256".into());
    };
    let caller = replay::replay_caller(extra)?;
    let grid: Value = serde_json::from_slice(&fs::read(grid)?)?;
    if grid["source"] != "LOCAL_ENRICHED_EVM_PLAN_REPLAY"
        || grid["errors"] != json!([])
        || grid["offline"] != true
        || grid["production"] != false
    {
        return Err("expected a complete local enriched grid".into());
    }
    let snapshots = grid["derived_snapshots"]
        .as_array()
        .ok_or("missing derived snapshots")?;
    let mut results = Vec::new();
    let mut cells = BTreeSet::new();
    for (index, row) in grid["rows"]
        .as_array()
        .ok_or("missing rows")?
        .iter()
        .enumerate()
    {
        let Some(id) = row["archive_id"].as_str().filter(|id| IDS.contains(id)) else {
            continue;
        };
        let derived = snapshots
            .iter()
            .find(|s| s["archive_id"] == id)
            .ok_or("missing archive")?;
        let raw = fs::read(Path::new(reports).join(id).join("report.json"))?;
        let report: Value = serde_json::from_slice(&raw)?;
        let original = &report["parser_baseline"]["body"];
        let proof = if id == IDS[0] {
            &derived["pair_evidence"]
        } else {
            &derived["balance_evidence"]
        };
        let snapshot: Snapshot = serde_json::from_value(derived["snapshot"].clone())?;
        let [pool] = snapshot.pools.as_slice() else {
            return Err("expected one pool".into());
        };
        let p = &row["execution_plan"];
        let q = &row["response"];
        if proof["report_sha256"] != hex::encode(Sha256::digest(&raw))
            || derived["original_snapshot_ref"] != original["reference"]
            || original["reference"]["block"] != derived["snapshot"]["reference"]["block"]
            || original["pools"][0]["pool_id"] != pool.pool_id
            || p["snapshot"] != derived["snapshot"]["reference"]
            || q["snapshotRef"] != p["snapshot"]
            || q["planHash"] != p["plan_hash"]
            || q["routes"] != p["allocation"]["routes"]
            || q["kind"] != row["request"]["kind"]
            || p["context"]["caller"] != row["request"]["caller"]
            || p["context"]["recipient"] != row["request"]["recipient"]
            || p["context"]["deadline_ms"] != q["validity"]["expiresAtMs"]
        {
            return Err("grid plan, snapshot or archive mismatch".into());
        }
        let plan = match q["kind"].as_str() {
            Some("EXACT_IN") => SplitPlan::ExactIn(serde_json::from_value(p.clone())?),
            Some("EXACT_OUT") => SplitPlan::ExactOut(serde_json::from_value(p.clone())?),
            _ => return Err("unexpected grid kind".into()),
        };
        let ctx = match &plan {
            SplitPlan::ExactIn(p) => &p.context,
            SplitPlan::ExactOut(p) => &p.context,
        };
        let executor = Executor {
            chain_key: pool.chain_key.clone(),
            target: target.clone(),
            code_sha256: code_sha256.clone(),
        };
        let (bound, archived) = if let Some(caller) = caller {
            let (rebuilt, bound, archived) =
                replay::replan(&plan, &snapshot, &executor, q, caller)?;
            (bound, Some((rebuilt, archived)))
        } else {
            (
                bind(
                    &plan,
                    &snapshot.pools,
                    &executor,
                    snapshot.reference.block.timestamp_ms,
                )?,
                None,
            )
        };
        if q["consumedIn"] != bound.amount_in.to_string()
            || q["grossBuyAmount"] != bound.amount_out.to_string()
            || !cells.insert((
                id,
                ctx.sell_token.clone(),
                matches!(plan, SplitPlan::ExactOut(_)),
            ))
        {
            return Err("amount mismatch or duplicate cell".into());
        }
        let mut result = json!({
            "index":index, "transaction":bound.transaction, "recipient":ctx.recipient,
            "deadline":((ctx.deadline_ms - 1)/1000).to_string(), "plan_hash":bound.plan_hash,
            "binding_hash":bound.binding_hash, "pool_state_hash":bound.pool_state_hash,
        });
        if let Some((rebuilt, archived)) = archived {
            result["replay_plan"] = serde_json::to_value(rebuilt)?;
            result["original_plan_hash"] = archived.plan_hash.into();
            result["original_binding_hash"] = archived.binding_hash.into();
        }
        results.push(result);
    }
    if cells.len() != 12 {
        return Err("expected both directions and quote kinds on all three chains".into());
    }
    println!("{}", serde_json::to_string(&results)?);
    Ok(())
}
