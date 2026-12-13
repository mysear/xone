//! Offline two-pool composition. Neither individual parser published this scope.
use super::{derivative, install, pairs, verify, Check, Replay};
use axum::http::StatusCode;
use num_bigint::BigUint;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{env, fs, io::Write, path::PathBuf};
use xone_domain::{scope_hash, v2_swap, Pool, Snapshot};

pub(super) const SOURCE: &str = "local-eth-multihop-replay";
const HASH: &str = "0x48ab82e7129eccd5b626d74dbdb9d60f5e3825272f7f89b1afa89b2c8df8abef";
const USDC: &str = "0xa0b86991c6218b36c1d19d4a2e9eb0ce3606eb48";
const DAI: &str = "0x6b175474e89094c44da98b954eedeac495271d0f";
const WETH: &str = "0xc02aaa39b223fe8d0a0e5c4f27ead9083c756cc2";
const SLIPPAGE_BPS: u32 = 37;
const POOLS: [&str; 2] = [
    "0xa478c2975ab1ea89e8196811f51a7b7ade33eb11",
    "0xb4e16d0168e52d35cacd2c6185b44281ec28c9dc",
];

pub(super) fn validate(snapshot: &Snapshot) -> Check<()> {
    let block = &snapshot.reference.block;
    if block.chain_key != "evm:1"
        || block.number_or_slot != 26511767
        || block.hash != HASH
        || snapshot.pools.len() != 2
    {
        return Err("wrong Ethereum replay bank".into());
    }
    for ((pool, id), token) in snapshot.pools.iter().zip(POOLS).zip([DAI, USDC]) {
        if pool.pool_id != id
            || pool.protocol != v2_swap::PROFILE
            || pool.token0 != token
            || pool.token1 != WETH
        {
            return Err("wrong Ethereum replay pair".into());
        }
    }
    snapshot.validate("chain-parser-go", 1).map_err(|e| e.0)
}

fn merge(first: &Value, second: &Value) -> Check<Value> {
    // Only the two pool lists and scope commitments may differ.
    let mut normalized = second.clone();
    normalized["reference"]["scope_hash"] = first["reference"]["scope_hash"].clone();
    normalized["pools"] = first["pools"].clone();
    if &normalized != first
        || [first, second]
            .iter()
            .any(|s| s["pools"].as_array().map(Vec::len) != Some(1))
    {
        return Err("cannot compose distinct Ethereum banks".into());
    }
    let mut joined = derivative(first, SOURCE)?;
    let mut pools: Vec<Pool> = [first, second]
        .iter()
        .map(|s| serde_json::from_value(s["pools"][0].clone()).map_err(|e| e.to_string()))
        .collect::<Check<_>>()?;
    pools.sort_by(|a, b| a.pool_id.cmp(&b.pool_id));
    joined["reference"]["scope_hash"] = scope_hash(&pools).map_err(|e| e.0)?.into();
    joined["pools"] = json!(pools);
    validate(&serde_json::from_value(joined.clone()).map_err(|e| e.to_string())?)?;
    Ok(joined)
}

fn load_pair(id: &str) -> Check<Value> {
    let root = PathBuf::from(env::var_os("XONE_GRID_REPORTS").ok_or("missing XONE_GRID_REPORTS")?);
    let bytes = fs::read(root.join(id).join("report.json")).map_err(|e| e.to_string())?;
    let report: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let digest = hex::encode(Sha256::digest(&bytes));
    pairs::derive(id, &report["parser_baseline"]["body"], &digest)
}

// Independent integer reference for the original router's two directions.
// Forward hops round down. Reverse hops add one even at exact division.
fn amounts(a: &Pool, b: &Pool, exact_out: bool) -> [BigUint; 3] {
    let hundred = |p: &Pool| BigUint::from(10u32).pow(if p.token0 == DAI { 20 } else { 8 });
    if exact_out {
        let required =
            |x: &BigUint, y: &BigUint, dy: &BigUint| x * dy * 1000u32 / ((y - dy) * 997u32) + 1u32;
        let dy = hundred(b);
        let weth = required(&b.reserve1.0, &b.reserve0.0, &dy);
        let dx = required(&a.reserve0.0, &a.reserve1.0, &weth);
        [dx, weth, dy]
    } else {
        let output = |x: &BigUint, y: &BigUint, dx: &BigUint| {
            let net = dx * 997u32;
            y * &net / (x * 1000u32 + net)
        };
        let dx = hundred(a);
        let weth = output(&a.reserve0.0, &a.reserve1.0, &dx);
        let dy = output(&b.reserve1.0, &b.reserve0.0, &weth);
        [dx, weth, dy]
    }
}

fn check_path(q: &Value, a: &Pool, b: &Pool, expected: &Value, exact_out: bool) -> Check<()> {
    let [route] = q["routes"].as_array().ok_or("missing routes")?.as_slice() else {
        return Err("expected one two-hop route".into());
    };
    let (path, trace) = if exact_out {
        (route, &route["amounts"])
    } else {
        (&route["path"], &q["routeSettlements"][0]["amounts"])
    };
    if path["tokens"] != json!([a.token0, WETH, b.token0])
        || path["edges"].as_array().map(Vec::len) != Some(2)
        || trace != expected
        || route["amount_in"] != expected[0]
        || route["amount_out"] != expected[2]
        || q["consumedIn"] != expected[0]
        || q["grossBuyAmount"] != expected[2]
    {
        return Err("two-hop amount or path mismatch".into());
    }
    for (i, pool) in [a, b].iter().enumerate() {
        let edge = &path["edges"][i];
        if edge["pool_id"] != pool.pool_id
            || edge["protocol"] != v2_swap::PROFILE
            || edge["to"] != path["tokens"][i + 1]
            || edge["zero_for_one"] != (i == 0)
        {
            return Err("two-hop edge mismatch".into());
        }
    }
    Ok(())
}

pub(super) async fn replay() -> Check<()> {
    let parents = [load_pair(pairs::IDS[0])?, load_pair(pairs::IDS[1])?];
    let snapshot = merge(&parents[0]["snapshot"], &parents[1]["snapshot"])?;
    let api = install(&snapshot, false)?;
    let typed: Snapshot = serde_json::from_value(snapshot.clone()).map_err(|e| e.to_string())?;
    let [dai, usdc] = typed.pools.as_slice() else {
        return Err("expected two pools".into());
    };
    let mut rows = vec![];
    let mut protection_rows = vec![];
    let mut rejections = vec![];
    for (a, b) in [(usdc, dai), (dai, usdc)] {
        for exact_out in [false, true] {
            let values = amounts(a, b, exact_out);
            let expected = json!(values.each_ref().map(ToString::to_string));
            let mut request = json!({"chainKey":"evm:1","sellToken":a.token0,"buyToken":b.token0,
                "caller":"0x1111111111111111111111111111111111111111",
                "recipient":"0x2222222222222222222222222222222222222222",
                "slippageBps":0,"verification":"FAST","constraints":{"maxHops":2}});
            let cases = if exact_out {
                request["kind"] = "EXACT_OUT".into();
                request["buyAmount"] = expected[2].clone();
                // Straddle the rounded slippage ceiling by one input atom.
                let ceiling = (&values[0] * (10000 + SLIPPAGE_BPS) + 9999u32) / 10000u32;
                let clipped = &ceiling - 1u32;
                vec![
                    (0, Some((values[0].clone(), values[0].clone()))),
                    (SLIPPAGE_BPS, Some((&ceiling + 1u32, ceiling))),
                    (SLIPPAGE_BPS, Some((clipped.clone(), clipped))),
                ]
            } else {
                request["kind"] = "EXACT_IN".into();
                request["sellAmount"] = expected[0].clone();
                vec![(0, None), (SLIPPAGE_BPS, None)]
            };
            for (bps, limits) in cases {
                let mut request = request.clone();
                request["slippageBps"] = bps.into();
                if let Some((budget, _)) = &limits {
                    request["maxSellAmount"] = budget.to_string().into();
                }
                let (status, quote) = Replay::post(&api, &request).await?;
                if status != StatusCode::OK {
                    return Err(format!("two-hop {request} failed: {status} {quote}"));
                }
                let plan = Replay::plan(&api, &quote).await?;
                verify::check(&request, &quote, &snapshot, &plan)?;
                check_path(&quote, a, b, &expected, exact_out)?;
                if let Some((budget, cap)) = limits {
                    if quote["maxSellAmount"] != cap.to_string()
                        || quote["unusedInputBudget"] != (budget - &values[0]).to_string()
                        || quote["minBuyAmount"] != expected[2]
                    {
                        return Err(format!("two-hop ExactOut limits mismatch: {request}"));
                    }
                } else {
                    let floor = &values[2] * (10000 - bps) / 10000u32;
                    if quote["minBuyAmount"] != floor.to_string() {
                        return Err(format!("two-hop ExactIn floor mismatch: {request}"));
                    }
                }
                let target = if bps == 0 {
                    &mut rows
                } else {
                    &mut protection_rows
                };
                target.push(
                    json!({"request":request,"response":quote,"execution_plan":plan,
                    "http_status":status.as_u16(),"amounts":expected}),
                );
            }
            if exact_out {
                request["maxSellAmount"] = (&values[0] - 1u32).to_string().into();
                let (status, error) = Replay::post(&api, &request).await?;
                if status != StatusCode::BAD_REQUEST
                    || error != json!({"error":"EXACT_OUT_MAX_INPUT"})
                {
                    return Err(format!(
                        "expected one-atom budget rejection: {status} {error}"
                    ));
                }
                rejections.push(
                    json!({"request":request,"response":error,"http_status":status.as_u16()}),
                );
            }
        }
    }
    let report = json!({"source":"LOCAL_ETH_MULTIHOP_PLAN_REPLAY","offline":true,"production":false,
        "parser_output":false,"freshness_claimed":false,"snapshot":snapshot,"rows":rows,
        "protection_rows":protection_rows,"rejections":rejections,"errors":[],"parents":parents});
    let output = env::var_os("XONE_GRID_OUTPUT").ok_or("missing XONE_GRID_OUTPUT")?;
    let bytes = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
    fs::File::create_new(output)
        .and_then(|mut f| f.write_all(&bytes))
        .map_err(|e| e.to_string())
}

#[test]
fn refuse_cross_block_or_generation_even_with_disjoint_scopes() {
    let first = json!({"reference":{"block":{"number_or_slot":26511767,"hash":HASH},
        "online_generation":2,"scope_hash":"one"},"pools":[{"pool_id":POOLS[0]}]});
    let mut second = first.clone();
    second["reference"]["scope_hash"] = "two".into();
    second["pools"][0]["pool_id"] = POOLS[1].into();
    for (pointer, replacement) in [
        ("/reference/block/hash", json!("other")),
        ("/reference/block/number_or_slot", json!(26511768)),
        ("/reference/online_generation", json!(3)),
    ] {
        let mut changed = second.clone();
        *changed.pointer_mut(pointer).unwrap() = replacement;
        assert_eq!(
            merge(&first, &changed).unwrap_err(),
            "cannot compose distinct Ethereum banks"
        );
    }
}
