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
    let mut adapters: Vec<_> = pools.iter().map(|p| &p.adapter_version).collect();
    adapters.sort();
    adapters.dedup();
    snapshot.reference.adapter_set_hash = hash(&adapters).unwrap();
    snapshot.pools = pools;
    api.replica.install_baseline(snapshot).unwrap();
    api
}

const PROFILES: [(&str, &str, &str); 2] = [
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
];

fn fixture_pool(chain: &str, protocol: &str, fixture: &str) -> Value {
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
    raw
}

#[tokio::test]
async fn volatile_context_requires_observed_balances_and_a_single_route() {
    for (chain, protocol, fixture) in PROFILES {
        let mut raw = fixture_pool(chain, protocol, fixture);
        let estimates = setup(vec![serde_json::from_value(raw.clone()).unwrap()]);
        // Seven donated atoms must affect both swap directions.
        raw["stable"]["raw_balance0"] = json!("1000007");
        raw["stable"]["raw_balance1"] = raw["reserve1"].clone();
        let pool: Pool = serde_json::from_value(raw).unwrap();
        let mut other = pool.clone();
        other.pool_id = format!("0x{:040x}", 33);
        let funded = setup(vec![pool.clone(), other]);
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
        }
    }
}

// Each test pair has reserves (1M, 2M) and a donation to token0. Enumerate
// positive payments in atomic units, independently of router search and math.
fn minimum(output: u64, reverse: bool, donation: u64, fee: u64) -> u64 {
    let (x, y, incoming, outgoing) = if reverse {
        (2_000_000, 1_000_000, 0, donation)
    } else {
        (1_000_000, 2_000_000, donation, 0)
    };
    (1..=10_000)
        .find(|n| {
            let gross = n + incoming;
            let after_in = x + gross - gross * fee / 10_000;
            let after_out = y + outgoing - output - outgoing * fee / 10_000;
            after_in * after_out >= x * y
        })
        .unwrap()
}

fn check_plan_aliases(req: &Value, quote: &Value, implementation: &str) {
    use xone_execution_plan::{exact_out::build, Context};
    use xone_optimizer::exact_out::ExactOutAllocation;

    let context = Context {
        chain_key: req["chainKey"].as_str().unwrap().into(),
        sell_token: req["sellToken"].as_str().unwrap().into(),
        buy_token: req["buyToken"].as_str().unwrap().into(),
        caller: req["caller"].as_str().unwrap().into(),
        recipient: req["recipient"].as_str().unwrap().into(),
        deadline_ms: 1,
        slippage_bps: 0,
    };
    let allocation: ExactOutAllocation = serde_json::from_value(json!({
        "required_input": quote["requiredSellAmount"], "target_output": quote["buyAmount"],
        "input_budget": quote["inputBudget"], "unused_input_budget": quote["unusedInputBudget"],
        "routes": quote["routes"]
    }))
    .unwrap();
    let snapshot = serde_json::from_value(quote["snapshotRef"].clone()).unwrap();
    let policy = quote["economicPolicyHash"].as_str().unwrap();
    build(&context, &allocation, &snapshot, policy).unwrap();
    for caller in [true, false] {
        let mut bad = context.clone();
        if caller {
            bad.caller = implementation.into();
        } else {
            bad.recipient = implementation.into();
        }
        assert_eq!(
            build(&bad, &allocation, &snapshot, policy).unwrap_err().0,
            "EXACT_OUT_EXECUTION_ACCOUNT_ALIAS"
        );
    }
    let mut bad = allocation.clone();
    bad.routes[0].edges[1].pool_id = implementation.into();
    assert!(build(&context, &bad, &snapshot, policy).is_err());
    let mut bad = allocation;
    let route = &mut bad.routes[0];
    route.tokens[1] = implementation.into();
    route.edges[0].to = implementation.into();
    route.edges[0].zero_for_one = true;
    route.edges[1].zero_for_one = false;
    assert!(build(&context, &bad, &snapshot, policy).is_err());
}

#[tokio::test]
async fn funded_volatile_paths_use_each_observed_balance_and_choose_the_cheapest_route() {
    for (chain, protocol, fixture) in PROFILES {
        let mut raw = fixture_pool(chain, protocol, fixture);
        let (factory, implementation) = match chain {
            "evm:8453" => (
                "0x420dd381b31aef6683db6b902084cb0ffece40da",
                "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
            ),
            "evm:10" => (
                "0xf1046053aa5682b4f9a81b5481394da16be5ff5a",
                "0x95885af5492195f0754be71ad1545fe81364e531",
            ),
            _ => unreachable!(),
        };
        raw["stable"]["factory"] = json!(factory);
        raw["stable"]["implementation"] = json!(implementation);
        raw["stable"]["implementation_code_sha256"] = json!("c".repeat(64));
        raw["stable"]["raw_balance0"] = json!("1000007");
        raw["stable"]["raw_balance1"] = json!("2000000");
        let first: Pool = serde_json::from_value(raw.clone()).unwrap();
        raw["pool_id"] = json!(format!("0x{:040x}", 33));
        raw["token0"] = json!(first.token1);
        raw["token1"] = json!(format!("0x{:040x}", 44));
        raw["fee_numerator"] = json!(100);
        raw["stable"]["raw_balance0"] = json!("1000123");
        let last: Pool = serde_json::from_value(raw).unwrap();
        let mut direct = first.clone();
        direct.pool_id = format!("0x{:040x}", 34);
        direct.token1 = last.token1.clone();
        let path = setup(vec![first.clone(), last.clone()]);
        let competing = setup(vec![first.clone(), last.clone(), direct]);
        let mut unobserved = last.clone();
        let state = unobserved.stable.as_mut().unwrap();
        state.raw_balance0 = None;
        state.raw_balance1 = None;
        let mut foreign = last.clone();
        foreign.stable.as_mut().unwrap().factory = format!("0x{:040x}", 77);
        let mut stable = last.clone();
        stable.protocol = protocol.replace("volatile", "stable");
        stable.adapter_version = stable.adapter_version.replace("volatile", "stable");
        let mut changed_impl = last.clone();
        changed_impl
            .stable
            .as_mut()
            .unwrap()
            .implementation_code_sha256 = "d".repeat(64);
        let mut alias = last.clone();
        alias.pool_id = first.token0.clone();
        let blocked = [unobserved, foreign, stable, changed_impl, alias]
            .map(|pool| setup(vec![first.clone(), pool]));
        for reverse in [false, true] {
            let (sell, buy, mid, required) = if reverse {
                let mid = minimum(1000, true, 7, 30);
                (
                    &last.token1,
                    &first.token0,
                    mid,
                    minimum(mid, true, 123, 100),
                )
            } else {
                let mid = minimum(1000, false, 123, 100);
                (&first.token0, &last.token1, mid, minimum(mid, false, 7, 30))
            };
            let mut req = json!({
                "chainKey": chain, "kind": "EXACT_OUT", "sellToken": sell, "buyToken": buy,
                "buyAmount": "1000", "maxSellAmount": "10000", "slippageBps": 0, "verification": "FAST",
                "caller": format!("0x{:040x}", 51), "recipient": format!("0x{:040x}", 52)
            });
            let quote = path
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            assert_eq!(quote["requiredSellAmount"], required.to_string());
            assert_eq!(quote["unusedInputBudget"], (10_000 - required).to_string());
            assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
            assert_eq!(
                quote["routes"][0]["tokens"],
                json!([sell, first.token1, buy])
            );
            assert_eq!(
                quote["routes"][0]["amounts"],
                json!([required.to_string(), mid.to_string(), "1000"])
            );
            assert_eq!(
                quote["quality"]["pathPolicy"][protocol],
                "SIMPLE_PATH_SINGLE_FACTORY_OBSERVED_BALANCES"
            );
            assert!(quote["planHash"].is_string());
            check_plan_aliases(&req, &quote, implementation);

            let best = competing
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            let direct_in = minimum(1000, reverse, 7, 30);
            assert_eq!(
                best["requiredSellAmount"],
                required.min(direct_in).to_string()
            );
            assert_eq!(best["routes"].as_array().unwrap().len(), 1);
            assert_eq!(
                best["routes"][0]["edges"].as_array().unwrap().len(),
                if reverse { 1 } else { 2 }
            );

            for (field, alias) in [("caller", &first.token1), ("recipient", &last.pool_id)] {
                let mut bad = req.clone();
                bad[field] = json!(alias);
                assert!(path
                    .quote_exact_out(serde_json::from_value(bad).unwrap())
                    .await
                    .is_err());
            }
            for api in &blocked {
                assert!(api
                    .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .is_err());
            }
            req["maxSellAmount"] = json!((required - 1).to_string());
            assert_eq!(
                path.quote_exact_out(serde_json::from_value(req).unwrap())
                    .await
                    .unwrap_err()
                    .0,
                "EXACT_OUT_MAX_INPUT"
            );
        }
    }
}
