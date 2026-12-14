//! Bind the quote, options, funding and fee responses to a controlled
//! EIP-1186 wallet state. The archived pool prices are not live observations.
use super::*;
use std::path::{Path, PathBuf};
use std::process::Command;

#[tokio::test]
#[ignore = "requires archived Base pools, compiled executors, XONE_BASE_FEE_ORACLE and XONE_BASE_APPROVAL_DIR"]
async fn base_approval_wallet_grid() {
    let output = PathBuf::from(std::env::var_os("XONE_BASE_APPROVAL_DIR").unwrap());
    std::fs::create_dir_all(&output).unwrap();
    let oracle = FeeOracle::start(std::env::var_os("XONE_BASE_FEE_ORACLE").unwrap());
    for (name, variable) in [
        ("split", "XONE_BASE_SPLIT_EXECUTOR_JSON"),
        ("slip", "XONE_BASE_SLIPSTREAM_EXECUTOR_JSON"),
    ] {
        let compiled: Value = serde_json::from_str(&std::env::var(variable).unwrap()).unwrap();
        for allowance in ["0", "1", "sufficient"] {
            export(&output, name, &compiled, allowance, &oracle).await;
        }
    }
}

async fn export(
    output: &Path,
    name: &str,
    compiled: &Value,
    allowance: &str,
    oracle: &std::sync::Arc<std::sync::Mutex<FeeOracle>>,
) {
    let (_, [mut first, other], mut block) = base_archive(20, Some(12), None);
    let script = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../frontend/test/base-approval-fixture.mjs");
    let generated = Command::new("node")
        .arg(script)
        .args([name, allowance])
        .arg(block.to_string())
        .output()
        .unwrap();
    assert!(
        generated.status.success(),
        "{}",
        String::from_utf8_lossy(&generated.stderr)
    );
    let wallet: Value = serde_json::from_slice(&generated.stdout).unwrap();
    let state = first.slipstream_context.as_mut().unwrap();
    let owner = wallet["owner"].as_str().unwrap().to_owned();
    let origin = state
        .origins
        .iter_mut()
        .find(|o| o.origin == state.view_origin)
        .unwrap();
    origin.origin.clone_from(&owner);
    state.view_origin.clone_from(&owner);
    block["hash"] = wallet["header"]["hash"].clone();
    state.block_hash = block["hash"].as_str().unwrap().to_owned();
    let mut snapshot = baseline(BASE);
    snapshot.reference.block = serde_json::from_value(block).unwrap();
    let single = name == "slip";
    let mut pools = vec![first.clone()];
    if !single {
        pools.push(other);
    }
    let executor = serde_json::from_value(compiled["config"].clone()).unwrap();
    let api = configured_snapshot(snapshot, pools, 2, 20, Some(12), Some(&executor));
    let options = get_json(&api, "/v1/quote-options").await;
    for (reverse, sell, buy, cap) in BASE_SAMPLES {
        for exact_out in [false, true] {
            let mut req = request(BASE, reverse);
            req["caller"] = json!(owner);
            req["constraints"]["maxHops"] = api.config.config.routing.max_hops.into();
            req["slippageBps"] = json!(if single { 50 } else { 0 });
            req["sellToken"] = json!(if reverse {
                &first.token1
            } else {
                &first.token0
            });
            req["buyToken"] = json!(if reverse {
                &first.token0
            } else {
                &first.token1
            });
            let quote = if exact_out {
                req["buyAmount"] = json!(buy.to_string());
                req["maxSellAmount"] = json!(cap.to_string());
                api.quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap()
            } else {
                req.as_object_mut().unwrap().remove("buyAmount");
                req.as_object_mut().unwrap().remove("maxSellAmount");
                req["kind"] = json!("EXACT_IN");
                req["sellAmount"] = json!(sell.to_string());
                api.quote(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap()
            };
            let template = base_post(&api, &quote, json!({}), 200, None).await;
            let runtime = compiled["runtime"].as_str().unwrap();
            let (build, _) = base_rpc_observation(
                &api,
                &quote,
                (runtime, Some(&wallet)),
                &template,
                false,
                None,
                None,
            )
            .await;
            assert_eq!(
                build["callerApproval"]["status"] == "SUFFICIENT",
                allowance == "sufficient"
            );
            // Exercise the API even for an underfunded client that bypasses the UI.
            let (fees, _) = base_rpc_observation(
                &api,
                &quote,
                (runtime, Some(&wallet)),
                &template,
                true,
                Some(oracle.clone()),
                None,
            )
            .await;
            let mut sample = json!({"quote":quote,"options":options,"request":req,"build":build,"runtime":runtime});
            if allowance == "sufficient" {
                for field in [
                    "bindingHash",
                    "transaction",
                    "callerApproval",
                    "callerBalance",
                ] {
                    assert_eq!(fees[field], build[field]);
                }
                sample["feesRequest"] = json!({"checkBaseFees":base_fee_request()});
                sample["feesBuild"] = fees;
            } else {
                assert_eq!(fees["error"], "BASE_V3_SPLIT_FUNDING_REQUIRED");
                assert!(fees.get("transaction").is_none());
            }
            let file = format!("{name}-{reverse}-{exact_out}-{allowance}.json");
            write_archive(output.join(file).into_os_string(), &sample);
        }
    }
}
