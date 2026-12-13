//! The four fixed calls are exported. Only fresh, temporary callers sign.
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use xone_quote_api::Api;

#[path = "../launch_grid/lfj_http.rs"]
mod http;
#[path = "../launch_grid/lfj_receipt.rs"]
mod receipt;
#[path = "../launch_grid/lfj_rpc.rs"]
mod rpc;
#[path = "../launch_grid/lfj_signed.rs"]
mod signed;
#[path = "../launch_grid/lfj_signed_vm.rs"]
mod signed_vm;
use self::http::{build, build_as};

pub(super) const TENANT: &str = signed::TENANT;

pub(super) async fn verify(api: &Api, rows: &mut [Value], runtime: &str) {
    assert_eq!(rows.len(), 4, "RPC replay requires XONE_LFJ_V3_BOTH=1");
    let target = rows[0]["build"]["transaction"]["to"].as_str().unwrap();
    let archive = rpc::Archive::read(target, runtime, true);
    for (index, row) in rows.iter_mut().enumerate() {
        row["rpc"] = archive
            .verify(
                api,
                &row["request"],
                &row["response"],
                &row["build"],
                rpc::Order::Fixed(index),
            )
            .await;
    }
    // The four small calls can round to the same output under both orders.
    // A larger ExactIn stays in the same LFJ bin and V3 liquidity interval
    // but exposes the price impact of earlier trades in the block.
    let mut larger = rows[2]["request"].clone();
    larger["sellAmount"] = json!("331500");
    let journal = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    let builder = crate::signed_binding::builder(api, &journal);
    let mut cases = Vec::new();
    for (index, mut req) in rows
        .iter()
        .map(|row| row["request"].clone())
        .chain([larger])
        .enumerate()
    {
        let (key, caller) = signed::identity();
        req["caller"] = json!(caller);
        crate::signed_binding::browser_constraints(&builder, &mut req);
        let q = if req["kind"] == "EXACT_IN" {
            builder
                .quote(serde_json::from_value(req.clone()).unwrap())
                .await
        } else {
            builder
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
        }
        .unwrap();
        if let Some(row) = rows.get(index) {
            for name in [
                "kind",
                "consumedIn",
                "grossBuyAmount",
                "minBuyAmount",
                "intermediateSurplus",
                "outputSurplus",
            ] {
                assert_eq!(q[name], row["response"][name]);
            }
        } else {
            assert_eq!(q["consumedIn"], "331500");
            assert_eq!(q["grossBuyAmount"], "100045268");
        }
        let template = build(&builder, &q, json!({}), StatusCode::OK).await;
        assert_eq!(template["transaction"]["from"], caller);
        archive
            .verify(
                &builder,
                &req,
                &q,
                &template,
                rpc::Order::Synthetic(&key, &mut cases),
            )
            .await;
    }
    drop(builder);
    assert_eq!(cases.len(), rows.len() + 1);
    println!("LFJ/V3: four fixed orders, five ephemeral signatures, changed proxies, head, nonce, output, refund and permission rejections");
    let script = PathBuf::from(
        std::env::var_os("XONE_LFJ_V3_SIGNED_VM").expect("missing XONE_LFJ_V3_SIGNED_VM"),
    );
    assert!(
        script.is_absolute(),
        "XONE_LFJ_V3_SIGNED_VM must be absolute"
    );
    let window = PathBuf::from(std::env::var_os("XONE_AVALANCHE_WINDOW").unwrap());
    let observations = signed_vm::run(script.as_os_str(), &window, &cases);
    receipt::check(api, &archive, &cases, &observations, &journal).await;
}
