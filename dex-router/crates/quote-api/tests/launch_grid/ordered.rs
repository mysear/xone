//! Offline quote and calldata export for the locally deployed OrderedV2Split.
use super::{load, verify, Check, Replay};
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::{env, fs::File, io::Write, path::PathBuf};
use xone_domain::{
    hash, scope_hash, v2_swap, BlockRef, Gap, Pool, Snapshot, SnapshotRef, SCHEMA_VERSION,
};
use xone_execution_plan::ordered_v2::{bind, SplitExecutor, SplitPlan};
use xone_quote_api::Api;

const SOURCE: &str = "LOCAL_ORDERED_V2_SPLIT";
pub(super) const AMOUNT: &str = "1000000000000000000000";
pub(super) const CAP: &str = "2000000000000000000000";

fn snapshot(input: &Value) -> Check<Snapshot> {
    let block: BlockRef =
        serde_json::from_value(input["block"].clone()).map_err(|e| e.to_string())?;
    let pools: Vec<Pool> =
        serde_json::from_value(input["pools"].clone()).map_err(|e| e.to_string())?;
    if block.chain_key != "evm:1337"
        || block.number_or_slot < 2
        || pools.len() != 4
        || pools.iter().any(|p| {
            p.protocol != v2_swap::PROFILE || p.adapter_version != pools[0].adapter_version
        })
    {
        return Err("expected four complete local V2 pairs".into());
    }
    let snapshot = Snapshot {
        history_gaps: vec![Gap {
            from: 1,
            to: block.number_or_slot - 1,
            reason: "HEAD_FIRST_HISTORY_DECOUPLED".into(),
        }],
        history_gap_archive: None,
        source: SOURCE.into(),
        reference: SnapshotRef {
            block,
            canonical_epoch: 1,
            journal_seq: 1,
            schema_version: SCHEMA_VERSION,
            adapter_set_hash: hash(&[&pools[0].adapter_version]).map_err(|e| e.0)?,
            online_generation: 1,
            scope_hash: scope_hash(&pools).map_err(|e| e.0)?,
            writer_epoch: 1,
            owner_service: "chain-parser-go".into(),
            owner_assignment_version: 1,
        },
        pools,
    };
    snapshot.validate("chain-parser-go", 1).map_err(|e| e.0)?;
    Ok(snapshot)
}

pub(super) struct Fixture {
    pub snapshot: Snapshot,
    pub tokens: [String; 4],
    pub executor: SplitExecutor,
    pub allowed: [String; 2],
    pub caller: String,
    pub recipient: String,
    pub config: xone_config::ConfigSnapshot,
    pub economic_policy: Value,
}

pub(super) fn fixture() -> Check<Fixture> {
    let path =
        PathBuf::from(env::var_os("XONE_ORDERED_INPUT").ok_or("missing XONE_ORDERED_INPUT")?);
    let input = load(&path)?;
    let snapshot = snapshot(&input)?;
    let tokens: [String; 4] =
        serde_json::from_value(input["tokens"].clone()).map_err(|e| e.to_string())?;
    let executor: SplitExecutor =
        serde_json::from_value(input["executor"].clone()).map_err(|e| e.to_string())?;
    // This allowlist is scoped to the ephemeral deployment. The independent
    // replay verifies deployed bytecode and target identities before use.
    let allowed = [executor.target.clone(), executor.router.target.clone()];
    let (config, economic_policy) =
        super::replay_config(&snapshot.reference.block.chain_key, |raw| {
            raw["routing"]["split_parts"] = 4.into();
            raw["routing"]["max_splits"] = 2.into();
            raw["routing"]["max_allocation_evaluations"] = 16.into();
            raw["routing"]["quote_ttl_ms"] = 60000.into();
            raw["api"]["quote_timeout_ms"] = 5000.into();
        })?;
    Ok(Fixture {
        snapshot,
        tokens,
        executor,
        allowed,
        config,
        economic_policy,
        caller: input["caller"].as_str().ok_or("missing caller")?.into(),
        recipient: input["recipient"]
            .as_str()
            .ok_or("missing recipient")?
            .into(),
    })
}

pub(super) async fn replay() -> Check<()> {
    let Fixture {
        snapshot,
        tokens,
        executor,
        allowed,
        caller,
        recipient,
        config,
        economic_policy,
    } = fixture()?;
    let api = Api::new(config).map_err(|e| e.0)?;
    api.replica
        .install_baseline(snapshot.clone())
        .map_err(|e| e.0)?;
    let mut rows = Vec::new();
    for (sell, buy) in [(0, 3), (3, 0)] {
        for exact_out in [false, true] {
            let mut request = json!({
                "chainKey":snapshot.reference.block.chain_key,"caller":caller,
                "recipient":recipient,"sellToken":tokens[sell],"buyToken":tokens[buy],
                "slippageBps":50,"verification":"FAST"
            });
            if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = AMOUNT.into();
                request["maxSellAmount"] = CAP.into();
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = AMOUNT.into();
            }
            let (status, quote) = Replay::post(&api, &request).await?;
            if status != StatusCode::OK {
                return Err(format!("ordered {request} failed: {status} {quote}"));
            }
            let plan = Replay::plan(&api, &quote).await?;
            verify::check_with_api(&api, &request, &quote, &plan)?;
            let search = &quote["quality"]["allocationSearch"];
            if search["maxEvaluations"] != 16
                || !search["evaluations"]
                    .as_u64()
                    .is_some_and(|n| (1..=16).contains(&n))
                || search["selectedOutsideGrid"] != true
                || quote["routes"].as_array().map(Vec::len) != Some(2)
            {
                return Err(format!(
                    "expected bounded off-grid split for {request}: {search}"
                ));
            }
            let split: SplitPlan =
                serde_json::from_value(json!({"kind":request["kind"],"plan":plan}))
                    .map_err(|e| e.to_string())?;
            let bound = bind(&split, &snapshot.pools, &executor, &allowed).map_err(|e| e.0)?;
            rows.push(json!({
                "request":request,"http_status":status.as_u16(),"response":quote,"execution_plan":plan,
                "transaction":bound.transaction,"binding_hash":bound.binding_hash,
                "leg_pools":bound.leg_pools,"pool_state_hash":bound.pool_state_hash
            }));
        }
    }
    let report = json!({"source":SOURCE,"offline":true,"production":false,"parser_output":false,
        "freshness_claimed":false,"economic_policy":economic_policy,
        "snapshot":snapshot,"rows":rows,"errors":[]});
    write_report(&report)
}

pub(super) fn write_report(report: &Value) -> Check<()> {
    let output = env::var_os("XONE_GRID_OUTPUT").ok_or("missing XONE_GRID_OUTPUT")?;
    let bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
    File::create_new(output)
        .and_then(|mut f| f.write_all(&bytes))
        .map_err(|e| e.to_string())
}
