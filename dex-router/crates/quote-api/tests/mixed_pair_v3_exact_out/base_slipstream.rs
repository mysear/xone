//! Feed the archived single-pool quote through the real planner, then export
//! its committed call for independent execution by base_slipstream.py.
use super::*;
use xone_execution_plan::base_v3_split::{
    bind_exact_in, bind_exact_out, bind_slipstream_exact_in, bind_slipstream_exact_out, Executor,
};

pub(super) async fn grid() {
    let compiled: Value =
        serde_json::from_str(&std::env::var("XONE_BASE_SLIPSTREAM_EXECUTOR_JSON").unwrap())
            .unwrap();
    let executor: Executor = serde_json::from_value(compiled["config"].clone()).unwrap();
    let (_, [pool, _], block) = base_archive(20, None, None);
    let mut snapshot = baseline(BASE);
    snapshot.reference.block = serde_json::from_value(block.clone()).unwrap();
    // Keep the ordinary two-split search policy, but restrict the published
    // inventory to the archived Slipstream pool before requesting a quote.
    let api = configured_snapshot(snapshot, vec![pool.clone()], 2, 20, None, Some(&executor));
    let runtime = compiled["runtime"].as_str().unwrap();
    let oracle = FeeOracle::start(std::env::var_os("XONE_BASE_FEE_ORACLE").unwrap());
    let origin = &pool.slipstream_context.as_ref().unwrap().view_origin;
    let mut rows = Vec::new();
    for (reverse, sell, buy, cap) in BASE_SAMPLES {
        for (divisor, bps) in [(1, 0u64), (10, 0), (100, 0), (10, 50)] {
            for exact_out in [false, true] {
                let mut req = request(BASE, reverse);
                req["caller"] = json!(origin);
                req["slippageBps"] = json!(bps);
                let (input, output) = if reverse {
                    (&pool.token1, &pool.token0)
                } else {
                    (&pool.token0, &pool.token1)
                };
                req["sellToken"] = json!(input);
                req["buyToken"] = json!(output);
                let (sold, bought, quote) = if exact_out {
                    let target = buy / divisor;
                    let paid = concentrated_input(&pool, reverse, target);
                    req["buyAmount"] = json!(target.to_string());
                    req["maxSellAmount"] = json!(cap.to_string());
                    let quote = api
                        .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                        .await
                        .unwrap();
                    assert_eq!(quote["unusedInputBudget"], (cap - paid).to_string());
                    (paid, target, quote)
                } else {
                    let paid = sell / divisor;
                    let fields = req.as_object_mut().unwrap();
                    fields.remove("buyAmount");
                    fields.remove("maxSellAmount");
                    req["kind"] = json!("EXACT_IN");
                    req["sellAmount"] = json!(paid.to_string());
                    let quote = api
                        .quote(serde_json::from_value(req.clone()).unwrap())
                        .await
                        .unwrap();
                    (paid, base_output(&pool, reverse, paid), quote)
                };
                assert_eq!(quote["snapshotRef"]["block"], block);
                assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
                assert_eq!(quote["consumedIn"], sold.to_string());
                assert_eq!(quote["grossBuyAmount"], bought.to_string());
                let mut row = quote_evidence(&api, req, quote).await;
                let raw = &row["plan"];
                let pools = std::slice::from_ref(&pool);
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_millis()
                    .try_into()
                    .unwrap();
                let mut alias = executor.clone();
                alias.target.clone_from(&pool.pool_id);
                let bound = if exact_out {
                    let plan = serde_json::from_value(raw.clone()).unwrap();
                    let bind = |exec, time| bind_slipstream_exact_out(&plan, pools, exec, time);
                    assert!(bind_exact_out(&plan, pools, &executor, now).is_err());
                    assert!(bind(&alias, now).is_err());
                    assert!(bind(&executor, plan.context.deadline_ms).is_err());
                    bind(&executor, now).unwrap()
                } else {
                    let plan = serde_json::from_value(raw.clone()).unwrap();
                    let bind = |exec, time| bind_slipstream_exact_in(&plan, pools, exec, time);
                    assert!(bind_exact_in(&plan, pools, &executor, now).is_err());
                    assert!(bind(&alias, now).is_err());
                    assert!(bind(&executor, plan.context.deadline_ms).is_err());
                    bind(&executor, now).unwrap()
                };
                assert_eq!(bound.plan_hash, row["response"]["planHash"]);
                let limit = if exact_out {
                    (u128::from(sold) * u128::from(10_000 + bps))
                        .div_ceil(10_000)
                        .min(u128::from(cap))
                } else {
                    u128::from(sold)
                };
                let minimum = if exact_out {
                    u128::from(bought)
                } else {
                    u128::from(bought) * u128::from(10_000 - bps) / 10_000
                };
                assert_eq!(bound.allowance.amount, bound.max_input);
                assert_eq!(bound.max_input.to_string(), limit.to_string());
                assert_eq!(bound.min_output.to_string(), minimum.to_string());
                assert_eq!(bound.pool_state_hashes.len(), 1);
                assert_eq!(bound.pool_state_hashes[&pool.pool_id], hash(&pool).unwrap());
                row["bound"] = json!(bound);
                collect_base_builds(&api, &mut row, Some(runtime), Some(&oracle), divisor == 1)
                    .await;
                rows.push(row);
            }
        }
    }
    api.replica.suspend(BASE);
    base_post(
        &api,
        &rows.last().unwrap()["response"],
        json!({}),
        409,
        Some("SNAPSHOT_REORGED"),
    )
    .await;
    write_archive(
        std::env::var_os("XONE_BASE_SLIPSTREAM_GRID_OUTPUT").unwrap(),
        &json!({"rows":rows}),
    );
}
