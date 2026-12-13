//! Archived Avalanche LBPair quotes through the ordinary HTTP build path.
use super::{
    load, replay_config, verify, Api, Body, Check, Mode, Replay, Request, ServiceExt, StatusCode,
    Value,
};
use axum::body::to_bytes;
use serde_json::json;
use std::{env, fs::File, path::PathBuf, sync::Arc};
use xone_domain::Snapshot;
use xone_execution_plan::{exact_out::ExactOutPlan, lfj_single, Plan};

#[path = "lfj_rpc.rs"]
mod rpc;
#[path = "lfj_signed.rs"]
mod signed;
#[path = "lfj_signed_vm.rs"]
mod signed_vm;

const CHAIN: &str = "evm:43114";
const ID: &str = "avalanche-lfj-v21";
const PAIR: &str = "0xd446eb1660f766d533beceef890df7a69d26f7d1";

async fn build(api: &Api, q: &Value, body: Value, expected: StatusCode) -> Value {
    build_as(api, q, body, expected, &api.config.token).await
}

async fn build_as(api: &Api, q: &Value, body: Value, expected: StatusCode, token: &str) -> Value {
    let id = q["quoteId"].as_str().unwrap();
    let response = api
        .handler()
        .oneshot(
            Request::post(format!("/v1/quotes/{id}/build"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    let value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 1 << 20).await.unwrap()).unwrap();
    if let Some(wire) = body["checkLfjSigned"]["signedTransaction"].as_str() {
        assert!(
            !value
                .to_string()
                .to_ascii_lowercase()
                .contains(&wire[wire.len() - 48..]),
            "signature echoed"
        );
    }
    assert_eq!(status, expected, "{value}");
    value
}

fn check_binding(
    snapshot: &Snapshot,
    plan: &Value,
    q: &Value,
    build: &Value,
    executor: &lfj_single::Executor,
) {
    let expiry = q["validity"]["expiresAtMs"].as_u64().unwrap();
    let exact_out = q["kind"] == "EXACT_OUT";
    let bind = |pools: &[xone_domain::Pool], agent: &lfj_single::Executor, at| {
        if exact_out {
            let p: ExactOutPlan = serde_json::from_value(plan.clone()).unwrap();
            lfj_single::bind_exact_out(&p, pools, agent, at)
        } else {
            let p: Plan = serde_json::from_value(plan.clone()).unwrap();
            lfj_single::bind_exact_in(&p, pools, agent, at)
        }
    };
    let before = expiry - 1;
    let pools = &snapshot.pools;
    let binding = bind(pools, executor, before).unwrap();
    assert!(bind(pools, executor, expiry).is_err());
    assert!(bind(&[], executor, before).is_err());
    for alias in [
        &plan["context"]["caller"],
        &plan["context"]["recipient"],
        &json!(PAIR),
    ] {
        let mut fake = executor.clone();
        fake.target = alias.as_str().unwrap().into();
        assert!(bind(pools, &fake, before).is_err());
    }
    assert_eq!(build["binding"], json!(binding));
    assert_eq!(build["bindingHash"], binding.binding_hash);
    assert_eq!(build["transaction"], json!(binding.transaction));
    assert_eq!(build["transaction"]["from"], plan["context"]["caller"]);
    assert_eq!(build["transaction"]["to"], executor.target);
    assert_eq!(build["binding"]["max_input"], q["consumedIn"]);
    assert_eq!(build["binding"]["min_output"], q["minBuyAmount"]);
    assert_eq!(build["binding"]["expected_output"], q["grossBuyAmount"]);
    assert_eq!(build["callerApproval"]["requiredInput"], q["consumedIn"]);
    assert_eq!(build["callerApproval"]["spender"], executor.target);
    assert_eq!(build["callerApproval"]["status"], "UNKNOWN");
    assert_eq!(build["callerBalance"]["status"], "UNKNOWN");
    assert_eq!(build["requiresSignature"], true);
    for f in [
        "verified",
        "signed",
        "submitted",
        "productionReady",
        "ready",
        "deploymentVerified",
        "independentExecutionVerified",
    ] {
        assert_eq!(build[f], false, "{f}");
    }
    for f in [
        "quoteId",
        "quoteViewId",
        "planHash",
        "snapshotRef",
        "executionBindingHash",
        "routeSettlementHash",
    ] {
        assert_eq!(build[f], q[f], "{f}");
    }
    if exact_out {
        assert_eq!(build["binding"]["output_surplus"], q["outputSurplus"]);
        assert_eq!(q["consumedIn"], q["requiredSellAmount"]);
    }
}

pub(super) async fn replay() -> Check<()> {
    let reports = PathBuf::from(env::var_os("XONE_GRID_REPORTS").ok_or("missing reports")?);
    let compiled: Value =
        serde_json::from_str(&env::var("XONE_LFJ_EXECUTOR_JSON").map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let executor: lfj_single::Executor =
        serde_json::from_value(compiled.get("config").unwrap_or(&compiled).clone())
            .map_err(|e| e.to_string())?;
    let archive = compiled.get("config").map(|_| {
        rpc::Archive::read(
            &executor.target,
            compiled["runtime"].as_str().expect("compiled LFJ runtime"),
        )
    });
    let vm = env::var_os("XONE_LFJ_SIGNED_VM");
    if vm.is_some() && archive.is_none() {
        return Err("signed LFJ execution requires --compile-with-runtime".into());
    }
    // Start with the four requests verified in the eight-chain handoff.
    let mut reference = Replay {
        mode: Mode::Plans,
        ..Default::default()
    };
    reference
        .evm(&reports, None, (ID, CHAIN, "lfj-lb-v21", PAIR, "134"))
        .await?;
    assert!(reference.errors.is_empty(), "{:?}", reference.errors);
    assert_eq!(reference.rows.len(), 4);
    let report = load(&reports.join(ID).join("report.json"))?;
    let snapshot: Snapshot = serde_json::from_value(report["parser_baseline"]["body"].clone())
        .map_err(|e| e.to_string())?;
    let (config, _) = replay_config(CHAIN, |raw| {
        raw["simulation"]["allowed_targets"] = json!([executor.target]);
        raw["api"]["lfj_single_execution"] = json!({(CHAIN):executor});
        raw["api"]["auth_token"] = json!("lfj-regression-test-operator");
        raw["api"]["tenants"]["observer"] = json!(xone_config::TenantPolicy {
            auth_token: signed::TENANT.into(),
            allowed_chains: vec![CHAIN.into()],
            allowed_sources: vec![snapshot.source.clone()],
            allowed_liquidity_sources: vec!["local-amm".into()],
            allowed_modes: vec!["EXACT_IN".into(), "EXACT_OUT".into()],
            allowed_verifications: vec!["FAST".into()],
            quote_requests_per_minute: 60,
            simulation_requests_per_minute: 30,
        });
    })?;
    let api = Api::new(config).map_err(|e| e.0)?;
    api.replica
        .install_baseline(snapshot.clone())
        .map_err(|e| e.0)?;
    let mut requests: Vec<Value> = reference
        .rows
        .iter()
        .map(|row| row["request"].clone())
        .collect();
    // Exhaust the active bin and exercise rounding above a reverse target.
    for (index, amount) in [(1, "135"), (3, "16343038735307")] {
        let mut cross = requests[index].clone();
        cross["buyAmount"] = json!(amount);
        requests.push(cross);
    }
    let mut rows = Vec::new();
    for (i, request) in requests.into_iter().enumerate() {
        let (status, q) = Replay::post(&api, &request).await?;
        assert_eq!(status, StatusCode::OK, "{request}: {q}");
        let plan = Replay::plan(&api, &q).await?;
        if i < 4 {
            for k in ["consumedIn", "grossBuyAmount", "minBuyAmount", "routes"] {
                assert_eq!(q[k], reference.rows[i]["response"][k]);
            }
        }
        if i == 5 {
            assert_eq!(q["outputSurplus"], "1");
            assert_eq!(q["grossBuyAmount"], "16343038735308");
        } else {
            verify::check_with_api(&api, &request, &q, &plan)?;
        }
        let result = build(&api, &q, json!({}), StatusCode::OK).await;
        check_binding(&snapshot, &plan, &q, &result, &executor);
        let mut disabled = api.clone();
        Arc::make_mut(&mut disabled.config)
            .config
            .api
            .lfj_single_execution
            .clear();
        let error = build(&disabled, &q, json!({}), StatusCode::UNPROCESSABLE_ENTITY).await;
        let fallback = if q["kind"] == "EXACT_IN" {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        } else {
            "EXECUTION_ADAPTER_UNSUPPORTED"
        };
        assert_eq!(error["error"], fallback);
        let mut denied = api.clone();
        Arc::make_mut(&mut denied.config)
            .config
            .simulation
            .allowed_targets
            .clear();
        let error = build(&denied, &q, json!({}), StatusCode::UNPROCESSABLE_ENTITY).await;
        assert_eq!(error["error"], "EXECUTION_ADAPTER_UNSUPPORTED");
        let error = build(
            &api,
            &q,
            json!({"checkEvmSimulation":true}),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(error["error"], "INVALID_BUILD_REQUEST");
        let mut row =
            json!({"request":request, "response":q, "execution_plan":plan, "build":result});
        if let Some(archive) = &archive {
            row["rpc"] = archive
                .verify(&api, &request, &q, &result, rpc::Order::Fixed(i))
                .await;
        }
        rows.push(row);
    }
    if let Some(archive) = &archive {
        let mut cases = Vec::new();
        for row in &rows {
            let (key, caller) = signed::identity();
            let mut req = row["request"].clone();
            req["caller"] = json!(caller);
            let (status, q) = Replay::post(&api, &req).await?;
            assert_eq!(status, StatusCode::OK, "{q}");
            for field in [
                "kind",
                "consumedIn",
                "grossBuyAmount",
                "minBuyAmount",
                "outputSurplus",
            ] {
                assert_eq!(q[field], row["response"][field], "{field}");
            }
            let template = build(&api, &q, json!({}), StatusCode::OK).await;
            assert_eq!(template["transaction"]["from"], caller);
            archive
                .verify(
                    &api,
                    &req,
                    &q,
                    &template,
                    rpc::Order::Synthetic(&key, &mut cases),
                )
                .await;
        }
        assert_eq!(cases.len(), 6);
        println!("LFJ: six latest-head preflights and six ephemeral signed type-2 checks, including cross-bin and surplus ExactOut");
        if let Some(script) = vm {
            signed_vm::run(&script, &reports, &cases);
        }
    }
    let file = File::create_new(env::var_os("XONE_GRID_OUTPUT").ok_or("missing output")?)
        .map_err(|e| e.to_string())?;
    serde_json::to_writer(file, &json!({"snapshot":snapshot,"rows":rows}))
        .map_err(|e| e.to_string())?;
    println!("LFJ: six unsigned HTTP builds, including cross-bin and surplus, with deadline, identity and configuration rejections");
    if archive.is_some() {
        println!("LFJ: six funding and simulation checks, insufficient funding, conflicting modes, wrong implementation, changed block and output mismatch");
    }
    Ok(())
}
