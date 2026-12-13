//! The four fixed calls are exported. Only fresh, temporary callers sign.
use axum::http::StatusCode;
use serde_json::{json, Value};
use std::{path::PathBuf, sync::Arc};
use xone_quote_api::Api;

#[path = "../launch_grid/lfj_http.rs"]
mod http;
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
    let mut cases = Vec::new();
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
        let (key, caller) = signed::identity();
        let mut req = row["request"].clone();
        req["caller"] = json!(caller);
        let q = if req["kind"] == "EXACT_IN" {
            api.quote(serde_json::from_value(req.clone()).unwrap())
                .await
        } else {
            api.quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
        }
        .unwrap();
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
        let template = build(api, &q, json!({}), StatusCode::OK).await;
        assert_eq!(template["transaction"]["from"], caller);
        archive
            .verify(
                api,
                &req,
                &q,
                &template,
                rpc::Order::Synthetic(&key, &mut cases),
            )
            .await;
    }
    assert_eq!(cases.len(), rows.len());
    println!("LFJ/V3: four funding, simulation and latest checks, four ephemeral signatures, changed proxies, head, nonce, output, refund and permission rejections");
    let script = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../integration/tools/acceptance/lfj_v3.cjs");
    let window = PathBuf::from(std::env::var_os("XONE_AVALANCHE_WINDOW").unwrap());
    signed_vm::run(script.as_os_str(), &window, &cases);
}
