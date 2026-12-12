use serde_json::{json, Value};
use xone_domain::{hash, Snapshot};
use xone_quote_api::Api;

#[path = "support/bound_v2_snapshot.rs"]
mod bound_v2_snapshot;

fn address(index: usize) -> String {
    format!("0x{index:040x}")
}

async fn request(api: &Api, out: bool, funded: bool) -> Value {
    let mut body = json!({
        "chainKey":"evm:31337", "verification":"FAST", "slippageBps":50,
        "sellToken":address(33), "buyToken":address(31)
    });
    if funded {
        body["caller"] = address(51).into();
        body["recipient"] = address(52).into();
    }
    if out {
        body["kind"] = "EXACT_OUT".into();
        body["buyAmount"] = "90".into();
        body["maxSellAmount"] = "1000".into();
        api.quote_exact_out(serde_json::from_value(body).unwrap())
            .await
            .unwrap()
    } else {
        body["kind"] = "EXACT_IN".into();
        body["sellAmount"] = "100".into();
        api.quote(serde_json::from_value(body).unwrap())
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn funded_quotes_commit_reverse_pool_order_and_limits_but_estimates_do_not() {
    let api = Api::new(xone_config::load("../../config/config-test.yaml", "dex-router").unwrap())
        .unwrap();
    let mut bank: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    bank.pools.truncate(2);
    for (i, pool) in bank.pools.iter_mut().enumerate() {
        pool.token0 = address(31 + i);
        pool.token1 = address(32 + i);
    }
    bound_v2_snapshot::bind(&mut bank);
    api.replica.install_baseline(bank.clone()).unwrap();
    let profile = &bank.pools[0].protocol;
    let adapter = &bank.pools[0].adapter_version;
    let key = format!("{profile}@{adapter}");
    for out in [false, true] {
        let estimate = request(&api, out, false).await;
        assert!(estimate.get("executionBinding").is_none());
        assert!(estimate.get("executionBindingHash").is_none());
        let q = request(&api, out, true).await;
        let binding = &q["executionBinding"];
        assert_eq!(q["executionBindingHash"], hash(binding).unwrap());
        assert_eq!(binding["caller"], address(51));
        assert_eq!(binding["recipient"], address(52));
        assert_eq!(binding["sellToken"], address(33));
        assert_eq!(binding["buyToken"], address(31));
        assert_eq!(binding["mode"], q["kind"]);
        assert_eq!(binding["expiresAtMs"], q["validity"]["expiresAtMs"]);
        assert_eq!(binding["routesHash"], hash(&q["routes"]).unwrap());
        assert_eq!(binding["costsHash"], hash(&q["costs"]).unwrap());
        for field in [
            "requestHash",
            "planHash",
            "quoteViewId",
            "minBuyAmount",
            "maxSellAmount",
            "refund",
            "grossBuyAmount",
            "consumedIn",
        ] {
            assert_eq!(binding[field], q[field]);
        }
        assert_eq!(binding["allowedProtocols"], json!([profile]));
        assert_eq!(binding["touchedPoolIds"], json!([address(2), address(1)]));
        assert_eq!(binding["steps"].as_array().unwrap().len(), 2);
        for i in 0..2 {
            assert_eq!(
                binding["steps"][i],
                json!({
                    "routeIndex":0,"hopIndex":i,"poolId":address(2-i),
                    "protocol":profile,"adapterVersion":adapter,"protocolViewId":q["protocolViewIds"][&key]
                })
            );
        }
        let cached = request(&api, out, true).await;
        assert_eq!(cached["executionBinding"], *binding);
        assert_eq!(cached["quoteId"], q["quoteId"]);
    }
}
