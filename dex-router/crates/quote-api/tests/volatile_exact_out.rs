use serde_json::{json, Value};
use xone_domain::{hash, scope_hash, Pool, Snapshot};
use xone_quote_api::Api;

fn setup(pools: Vec<Pool>) -> Api {
    let chain = &pools[0].chain_key;
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "volatile-context-regression".into();
    c.config.chains[0].key = chain.clone();
    c.config.routing.max_state_age_ms = 315360000000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 2;
    c.config.routing.split_parts = 4;
    c.config.api.quote_timeout_ms = 30000;
    let api = Api::new(c).unwrap();
    let mut snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    snapshot.reference.block.chain_key = chain.clone();
    snapshot.reference.scope_hash = scope_hash(&pools).unwrap();
    snapshot.reference.adapter_set_hash = hash(&vec![pools[0].adapter_version.clone()]).unwrap();
    snapshot.pools = pools;
    api.replica.install_baseline(snapshot).unwrap();
    api
}

#[tokio::test]
async fn volatile_context_requires_observed_balances_and_a_single_pair() {
    for (chain, protocol, fixture) in [
        (
            "evm:8453",
            "aerodrome-v2-volatile",
            include_str!("../../../test/contracts/stable-quotes.json"),
        ),
        (
            "evm:10",
            "velodrome-v2-volatile",
            include_str!("../../../test/contracts/velodrome-v2-quotes.json"),
        ),
    ] {
        let corpus: Value = serde_json::from_str(fixture).unwrap();
        let mut raw = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["pool"]["protocol"] == protocol)
            .unwrap()["pool"]
            .clone();
        raw["chain_key"] = json!(chain);
        raw["fee_numerator"] = json!(30);
        raw["reserve0"] = json!("1000000");
        raw["reserve1"] = json!("2000000");
        for field in ["raw_balance0", "raw_balance1"] {
            raw["stable"].as_object_mut().unwrap().remove(field);
        }
        let estimates = setup(vec![serde_json::from_value(raw.clone()).unwrap()]);
        // Seven donated atoms must affect both swap directions.
        raw["stable"]["raw_balance0"] = json!("1000007");
        raw["stable"]["raw_balance1"] = raw["reserve1"].clone();
        let pool: Pool = serde_json::from_value(raw).unwrap();
        let mut other = pool.clone();
        other.pool_id = format!("0x{:040x}", 33);
        let funded = setup(vec![pool.clone(), other.clone()]);
        for (sell, buy, x, y, extra_in, extra_out) in [
            (&pool.token0, &pool.token1, 1_000_000u64, 2_000_000u64, 7, 0),
            (&pool.token1, &pool.token0, 2_000_000, 1_000_000, 0, 7),
        ] {
            let mut req = json!({
                "chainKey": chain, "kind": "EXACT_OUT", "sellToken": sell, "buyToken": buy,
                "buyAmount": "1000", "maxSellAmount": "10000", "slippageBps": 0, "verification": "FAST"
            });
            let estimate = estimates
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            assert_eq!(estimate["estimateOnly"], true);
            req["caller"] = json!(format!("0x{:040x}", 51));
            req["recipient"] = json!(format!("0x{:040x}", 52));
            assert!(estimates
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .is_err());
            let quote = funded
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            let minimum = (1u64..=3000)
                .find(|&n| {
                    let inferred = n + extra_in;
                    (x + inferred - inferred * 30 / 10000) * (y + extra_out - 1000) >= x * y
                })
                .unwrap();
            assert_eq!(quote["requiredSellAmount"], minimum.to_string());
            assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
            assert_eq!(quote["routes"][0]["edges"].as_array().unwrap().len(), 1);
            assert!(quote["planHash"].is_string());
            assert_eq!(
                quote["quality"]["pathPolicy"][protocol],
                "SINGLE_POOL_OBSERVED_BALANCES"
            );
            for (field, alias) in [("caller", &pool.pool_id), ("recipient", buy)] {
                let mut invalid = req.clone();
                invalid[field] = json!(alias);
                assert!(funded
                    .quote_exact_out(serde_json::from_value(invalid).unwrap())
                    .await
                    .is_err());
            }
            if sell == &pool.token0 {
                other.token0 = pool.token1.clone();
                other.token1 = format!("0x{:040x}", 44);
                req["buyToken"] = json!(other.token1);
                let multihop = setup(vec![pool.clone(), other.clone()]);
                assert!(multihop
                    .quote_exact_out(serde_json::from_value(req).unwrap())
                    .await
                    .is_err());
            }
        }
    }
}
