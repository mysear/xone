//! Replay one archived plan against a loopback-only, read-only RPC fixture.
//! Executor and code pins come from stdin, never from the quote or the RPC.
#[path = "../../execution-plan/examples/direct_v2/replay.rs"]
mod replay;

use serde::Deserialize;
use serde_json::{json, Value};
use std::{env, fs, io};
use xone_domain::Snapshot;
use xone_execution_plan::ordered_v2::SplitPlan;
use xone_execution_preparation::evm_rpc::{
    direct_v2::{prepare_replay, Config},
    Request,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    config: Value,
    fees: Request,
}

fn replay_config(mut config: Value, url: &str) -> Result<Config, &'static str> {
    let parsed = reqwest::Url::parse(url).map_err(|_| "INVALID_REPLAY_URL")?;
    if parsed.scheme() != "http"
        || parsed.host_str() != Some("127.0.0.1")
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !url.starts_with("http://127.0.0.1:")
    {
        return Err("INVALID_REPLAY_URL");
    }
    let fields = config.as_object_mut().ok_or("INVALID_REPLAY_CONFIG")?;
    if fields.insert("url".into(), url.into()).is_some() {
        return Err("DUPLICATE_REPLAY_URL");
    }
    serde_json::from_value(config).map_err(|_| "INVALID_REPLAY_CONFIG")
}

fn cell(grid: &Value, index: usize) -> Result<(SplitPlan, Snapshot), &'static str> {
    let row = &grid["rows"][index];
    let id = row["archive_id"].as_str().ok_or("INVALID_REPLAY_INDEX")?;
    let expected = match id {
        "bsc-pancake-v2" => ("evm:56", "pancake-v2"),
        "base-aerodrome-v2" => ("evm:8453", "aerodrome-v2-volatile"),
        "optimism-velodrome-v2" => ("evm:10", "velodrome-v2-volatile"),
        _ => return Err("UNSUPPORTED_REPLAY_ARCHIVE"),
    };
    let mut derived = grid["derived_snapshots"]
        .as_array()
        .ok_or("MISSING_REPLAY_SNAPSHOTS")?
        .iter()
        .filter(|s| s["archive_id"] == id);
    let snapshot = &derived.next().ok_or("MISSING_REPLAY_SNAPSHOT")?["snapshot"];
    let p = &row["execution_plan"];
    let q = &row["response"];
    let r = &row["request"];
    let ctx = &p["context"];
    if grid["source"] != "LOCAL_ENRICHED_EVM_PLAN_REPLAY"
        || grid["offline"] != true
        || grid["production"] != false
        || grid["errors"] != json!([])
        || row["derived_snapshot"] != true
        || row["http_status"] != 200
        || derived.next().is_some()
        || snapshot["pools"][0]["protocol"] != expected.1
        || p["snapshot"] != snapshot["reference"]
        || q["snapshotRef"] != p["snapshot"]
        || q["planHash"] != p["plan_hash"]
        || q["routes"] != p["allocation"]["routes"]
        || q["kind"] != r["kind"]
        || q["chainKey"] != expected.0
        || r["chainKey"] != expected.0
        || ctx["chain_key"] != expected.0
        || ctx["caller"] != r["caller"]
        || ctx["recipient"] != r["recipient"]
        || ctx["sell_token"] != r["sellToken"]
        || ctx["buy_token"] != r["buyToken"]
        || ctx["slippage_bps"] != r["slippageBps"]
        || ctx["deadline_ms"] != q["validity"]["expiresAtMs"]
    {
        return Err("REPLAY_PLAN_MISMATCH");
    }
    let snapshot: Snapshot =
        serde_json::from_value(snapshot.clone()).map_err(|_| "INVALID_REPLAY_SNAPSHOT")?;
    if snapshot.pools.len() != 1 {
        return Err("INVALID_REPLAY_POOL_COUNT");
    }
    let plan = match q["kind"].as_str() {
        Some("EXACT_IN") if r["sellAmount"] == p["allocation"]["sell_amount"] => {
            serde_json::from_value(p.clone()).map(SplitPlan::ExactIn)
        }
        Some("EXACT_OUT")
            if r["buyAmount"] == p["allocation"]["target_output"]
                && r["maxSellAmount"] == p["allocation"]["input_budget"] =>
        {
            serde_json::from_value(p.clone()).map(SplitPlan::ExactOut)
        }
        _ => return Err("REPLAY_REQUEST_MISMATCH"),
    }
    .map_err(|_| "INVALID_REPLAY_PLAN")?;
    Ok((plan, snapshot))
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), &'static str> {
    let args: Vec<_> = env::args().collect();
    let [_, grid, index, url, extra @ ..] = args.as_slice() else {
        return Err("expected grid.json index loopback_url and stdin {config,fees}");
    };
    let caller = replay::replay_caller(extra)?;
    let input: Input =
        serde_json::from_reader(io::stdin().lock()).map_err(|_| "INVALID_REPLAY_INPUT")?;
    let config = replay_config(input.config, url)?;
    let grid: Value = serde_json::from_slice(&fs::read(grid).map_err(|_| "REPLAY_GRID_READ")?)
        .map_err(|_| "INVALID_REPLAY_GRID")?;
    let index = index.parse().map_err(|_| "INVALID_REPLAY_INDEX")?;
    let (plan, snapshot) = cell(&grid, index)?;
    let now_ms = snapshot.reference.block.timestamp_ms;
    let mut report = json!({
        "scope":"HISTORICAL_DIRECT_V2_LOOPBACK",
        "independent_production_verification":false,
        "op_fee_estimate_only":matches!(snapshot.reference.block.chain_key.as_str(), "evm:10" | "evm:8453"),
        "op_l1_fee_verified":false, "signed":false, "submitted":false
    });
    let plan = if let Some(caller) = caller {
        let (rebuilt, _, archived) = replay::replan(
            &plan,
            &snapshot,
            &config.executor,
            &grid["rows"][index]["response"],
            caller,
        )?;
        report["original_plan_hash"] = archived.plan_hash.into();
        rebuilt
    } else {
        plan
    };
    let result = prepare_replay(&config, &plan, &snapshot.pools, input.fees, now_ms).await;
    report["ok"] = result.is_ok().into();
    match result {
        Ok(prepared) => report["preparation"] = json!(prepared),
        Err(error) => report["error"] = error.0.into(),
    }
    println!("{report}");
    Ok(())
}
