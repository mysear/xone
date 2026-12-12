use serde_json::{json, Value};
use xone_domain::{hash, scope_hash, v2_swap, v3, Pool, Snapshot};
use xone_execution_plan::{exact_out::build, Context};
use xone_optimizer::exact_out::ExactOutAllocation;
use xone_quote_api::Api;

const CHAINS: [&str; 3] = ["evm:8453", "evm:10", "evm:56"];
const POLICY: &str = "MIXED_PAIR_V3_SINGLE_ROUTE_EXTERNAL_CALLBACK_FUNDING";

fn address(id: usize) -> String {
    format!("0x{id:040x}")
}

fn baseline(chain: &str) -> Snapshot {
    let mut s: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    s.reference.block.chain_key = chain.into();
    s
}

fn api(pools: Vec<Pool>) -> Api {
    let chain = &pools[0].chain_key;
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "mixed-pair-v3-regression".into();
    cfg.config.chains[0].key = chain.clone();
    cfg.config.routing.max_state_age_ms = 315360000000;
    cfg.config.routing.max_splits = 2;
    cfg.config.routing.split_parts = 4;
    cfg.config.api.quote_timeout_ms = 30000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline(chain);
    snapshot.reference.scope_hash = scope_hash(&pools).unwrap();
    let mut versions: Vec<_> = pools.iter().map(|p| &p.adapter_version).collect();
    versions.sort();
    versions.dedup();
    snapshot.reference.adapter_set_hash = hash(&versions).unwrap();
    snapshot.pools = pools;
    api.replica.install_baseline(snapshot).unwrap();
    api
}

fn pools(chain: &str) -> [Pool; 2] {
    let (factory, digest, protocol) = match chain {
        "evm:8453" => (
            "0x33128a8fc17869897dce68ed026d694621f6fdfd",
            "8545609892cc8d7d608dd4420ee110ab98448730570824fb029228e33846d28c",
            "uniswap-v3",
        ),
        "evm:10" => (
            "0x1f98431c8ad98523631ae4a59f267346ea31f984",
            "fd5e0ec0633afeb92b2f6b6cac36e13a9732bd1914f8158a78f127d51d54a572",
            "uniswap-v3",
        ),
        "evm:56" => (
            v3::PANCAKE_V3_BSC_FACTORY,
            v3::PANCAKE_V3_BSC_FACTORY_SHA256,
            "pancake-v3",
        ),
        _ => unreachable!(),
    };
    let corpus: Value =
        serde_json::from_str(include_str!("../../../test/contracts/v3-exact-out.json")).unwrap();
    let vector = corpus["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| {
            c["name"] == "balanced"
                && c["protocol"] == protocol
                && c["target"] == "1000"
                && c["zeroForOne"] == true
        })
        .unwrap();
    assert_eq!(vector["requiredInput"], v3_input(1000).to_string());
    let mut cl = vector["pool"].clone();
    cl["chain_key"] = json!(chain);
    cl["pool_id"] = json!(address(102));
    cl["token0"] = json!(address(20));
    cl["token1"] = json!(address(30));
    cl["v3"]["factory"] = json!(factory);
    cl["v3"]["factory_code_sha256"] = json!(digest);

    let mut pair = if chain == "evm:56" {
        let block = baseline(chain).reference.block;
        json!({
            "protocol":"pancake-v2", "adapter_version":"pancake-v2/core-1",
            "token_behavior":"standard", "fee_numerator":25, "fee_denominator":10000,
            "v2":{"factory":v2_swap::PANCAKE_FACTORY, "code_sha256":v2_swap::PANCAKE_PAIR_CODE_SHA256,
                "swap":{"raw_balance0":"1000007","raw_balance1":"2000000",
                    "block_timestamp_last":block.timestamp_ms / 1000 - 2,
                    "price0_cumulative_last":"0","price1_cumulative_last":"0","unlocked":true,
                    "factory_code_sha256":v2_swap::PANCAKE_FACTORY_CODE_SHA256,
                    "bank_block_number":block.number_or_slot,"bank_block_hash":block.hash,
                    "bank_unix_timestamp":block.timestamp_ms / 1000}}
        })
    } else {
        let (corpus, profile, factory, implementation) = if chain == "evm:8453" {
            (
                include_str!("../../../test/contracts/stable-quotes.json"),
                "aerodrome-v2-volatile",
                "0x420dd381b31aef6683db6b902084cb0ffece40da",
                "0xa4e46b4f701c62e14df11b48dce76a7d793cd6d7",
            )
        } else {
            (
                include_str!("../../../test/contracts/velodrome-v2-quotes.json"),
                "velodrome-v2-volatile",
                "0xf1046053aa5682b4f9a81b5481394da16be5ff5a",
                "0x95885af5492195f0754be71ad1545fe81364e531",
            )
        };
        let corpus: Value = serde_json::from_str(corpus).unwrap();
        let mut p = corpus["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["pool"]["protocol"] == profile)
            .unwrap()["pool"]
            .clone();
        p["fee_numerator"] = json!(30);
        p["stable"]["factory"] = json!(factory);
        p["stable"]["implementation"] = json!(implementation);
        p["stable"]["implementation_code_sha256"] = json!("c".repeat(64));
        p["stable"]["raw_balance0"] = json!("1000007");
        p["stable"]["raw_balance1"] = json!("2000000");
        p
    };
    pair["chain_key"] = json!(chain);
    pair["pool_id"] = json!(address(101));
    pair["token0"] = json!(address(10));
    pair["token1"] = json!(address(20));
    pair["reserve0"] = json!("1000000");
    pair["reserve1"] = json!("2000000");
    [pair, cl].map(|p| serde_json::from_value(p).unwrap())
}

// The balanced V3 fixture starts at unit price with L=3e9. All these
// targets stay inside one tick interval, far from a Q96 rounding boundary.
fn v3_input(out: u64) -> u64 {
    let l = 3_000_000_000u64;
    assert!((1..=10_000).contains(&out));
    (l * out)
        .div_ceil(l - out)
        .checked_mul(1_000_000)
        .unwrap()
        .div_ceil(997_000)
}

fn pair_input(chain: &str, reverse: bool, out: u64) -> u64 {
    let (x, y, extra_in, extra_out) = if reverse {
        (2_000_000u64, 1_000_000, 0, 7)
    } else {
        (1_000_000, 2_000_000, 7, 0)
    };
    if chain == "evm:56" {
        return x * out * 10_000 / ((y - out) * 9975) + 1;
    }
    (1..10_000)
        .find(|&input| {
            let inferred = input + extra_in;
            (x + inferred - inferred * 30 / 10_000) * (y + extra_out - out) >= x * y
        })
        .unwrap()
}

fn request(chain: &str, reverse: bool) -> Value {
    let (sell, buy) = if reverse { (30, 10) } else { (10, 30) };
    json!({
        "chainKey":chain, "kind":"EXACT_OUT","sellToken":address(sell),"buyToken":address(buy),
        "buyAmount":"1000","maxSellAmount":"10000","slippageBps":0,
        "caller":address(51),"recipient":address(52),"verification":"FAST"
    })
}

fn check_plan(req: &Value, q: &Value, factory: &str) {
    let context = Context {
        chain_key: req["chainKey"].as_str().unwrap().into(),
        sell_token: req["sellToken"].as_str().unwrap().into(),
        buy_token: req["buyToken"].as_str().unwrap().into(),
        caller: address(51),
        recipient: address(52),
        deadline_ms: 1,
        slippage_bps: 0,
    };
    let allocation: ExactOutAllocation = serde_json::from_value(json!({
        "required_input":q["requiredSellAmount"],"target_output":q["buyAmount"],
        "input_budget":q["inputBudget"],"unused_input_budget":q["unusedInputBudget"],"routes":q["routes"]
    })).unwrap();
    let snapshot = serde_json::from_value(q["snapshotRef"].clone()).unwrap();
    let policy = q["economicPolicyHash"].as_str().unwrap();
    build(&context, &allocation, &snapshot, policy).unwrap();
    for change in 0..5 {
        let mut bad = allocation.clone();
        let r = &mut bad.routes[0];
        match change {
            0 => r.factory = factory.into(),
            1 => r.edges[1].zero_for_one = !r.edges[1].zero_for_one,
            2 => r.edges[0].pool_id = factory.into(),
            3 => r.edges[1].pool_id = r.tokens[0].clone(),
            _ => r.edges[0].protocol = "aerodrome-slipstream".into(),
        }
        assert!(
            build(&context, &bad, &snapshot, policy).is_err(),
            "change {change}"
        );
    }
    let mut bad = context;
    bad.recipient = factory.into();
    assert!(build(&bad, &allocation, &snapshot, policy).is_err());
}

#[tokio::test]
async fn mixed_pair_v3_matches_both_hop_orders_and_competes_with_direct() {
    for chain in CHAINS {
        let [pair, cl] = pools(chain);
        let path = api(vec![pair.clone(), cl.clone()]);
        let mut direct = cl.clone();
        direct.pool_id = address(103);
        direct.token0 = pair.token0.clone();
        let competing = api(vec![pair.clone(), cl.clone(), direct]);
        for reverse in [false, true] {
            let (input, mid) = if reverse {
                let mid = pair_input(chain, true, 1000);
                (v3_input(mid), mid)
            } else {
                let mid = v3_input(1000);
                (pair_input(chain, false, mid), mid)
            };
            let mut req = request(chain, reverse);
            let quote = path
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            assert_eq!(quote["requiredSellAmount"], input.to_string());
            assert_eq!(quote["unusedInputBudget"], (10_000 - input).to_string());
            assert_eq!(quote["routes"].as_array().unwrap().len(), 1);
            let route = &quote["routes"][0];
            assert_eq!(route["factory"], "");
            assert_eq!(
                route["tokens"],
                json!([req["sellToken"], address(20), req["buyToken"]])
            );
            assert_eq!(
                route["amounts"],
                json!([input.to_string(), mid.to_string(), "1000"])
            );
            for protocol in [&pair.protocol, &cl.protocol] {
                assert_eq!(quote["quality"]["pathPolicy"][protocol.as_str()], POLICY);
            }
            check_plan(&req, &quote, &cl.v3.as_ref().unwrap().factory);
            let best = competing
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap();
            assert_eq!(
                best["requiredSellAmount"],
                input.min(v3_input(1000)).to_string()
            );
            assert_eq!(best["routes"].as_array().unwrap().len(), 1);
            assert_eq!(
                best["routes"][0]["edges"].as_array().unwrap().len(),
                if reverse { 1 } else { 2 }
            );
            assert_eq!(
                best["quality"]["pathPolicy"][cl.protocol.as_str()] == POLICY,
                !reverse
            );
            req["maxSellAmount"] = json!((input - 1).to_string());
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

#[tokio::test]
async fn funded_mixed_path_rejects_missing_pair_state_invalid_deployment_and_aliases() {
    for chain in CHAINS {
        let [pair, cl] = pools(chain);
        let req = request(chain, false);
        let mut incomplete = pair.clone();
        if let Some(v2) = incomplete.v2.as_mut() {
            v2.swap = None;
        } else {
            let stable = incomplete.stable.as_mut().unwrap();
            stable.raw_balance0 = None;
            stable.raw_balance1 = None;
        }
        let mut wrong = cl.clone();
        wrong.v3.as_mut().unwrap().factory_code_sha256 = "e".repeat(64);
        let mut alias = cl.clone();
        alias.pool_id = pair.token0.clone();
        for pools in [
            vec![incomplete, cl.clone()],
            vec![pair.clone(), wrong],
            vec![pair.clone(), alias],
        ] {
            assert!(api(pools)
                .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .is_err());
        }
        let mut bad = req;
        bad["caller"] = json!(cl.v3.as_ref().unwrap().factory);
        assert!(api(vec![pair, cl])
            .quote_exact_out(serde_json::from_value(bad).unwrap())
            .await
            .is_err());
    }
}
