use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use tower::ServiceExt;
use xone_domain::{hash, scope_hash, Pool, Snapshot};
use xone_quote_api::Api;
#[path = "support/balancer_exact_out_grid.rs"]
mod balancer_exact_out_grid;
const MAX: &str = "115792089237316195423570985008687907853269984665640564039457584007913129639935";
fn corpus() -> Value {
    serde_json::from_slice(
        &std::fs::read(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../test/contracts/stable-exact-out.json"
        ))
        .unwrap(),
    )
    .unwrap()
}
fn setup() -> (Api, Snapshot) {
    setup_with(|_| {})
}
fn setup_with(configure: impl FnOnce(&mut xone_config::Config)) -> (Api, Snapshot) {
    let mut c = xone_config::load(
        concat!(env!("CARGO_MANIFEST_DIR"), "/../../config/config-test.yaml"),
        "dex-router",
    )
    .unwrap();
    c.token = "stable-original-output-regression".into();
    c.config.routing.max_state_age_ms = 315360000000;
    c.config.routing.max_hops = 3;
    c.config.routing.max_splits = 2;
    c.config.routing.split_parts = 4;
    c.config.routing.max_candidates = 16;
    c.config.routing.max_expansions = 10000;
    c.config.api.requests_per_minute = 10000;
    c.config.api.quote_timeout_ms = 30000;
    configure(&mut c.config);
    let api = Api::new(c).unwrap();
    let snapshot: Snapshot =
        serde_json::from_str(include_str!("../../../test/fixtures/evm/baseline.json")).unwrap();
    (api, snapshot)
}
fn install(api: &Api, s: &mut Snapshot, pools: Vec<Pool>) {
    s.reference.online_generation += 1;
    s.reference.journal_seq += 1;
    s.reference.scope_hash = scope_hash(&pools).unwrap();
    s.reference.adapter_set_hash = hash(
        &pools
            .iter()
            .map(|p| p.adapter_version.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>(),
    )
    .unwrap();
    s.pools = pools;
    s.source = "CONTROLLED_STABLE_GIVEN_OUT_MATH".into();
    api.replica.install_baseline(s.clone()).unwrap();
}
async fn call(api: &Api, url: &str, body: Value) -> (StatusCode, Value) {
    let r = api
        .handler()
        .oneshot(
            Request::builder()
                .method(
                    if url.starts_with("/internal/") || url.ends_with("quote-options") {
                        "GET"
                    } else {
                        "POST"
                    },
                )
                .uri(url)
                .header("authorization", format!("Bearer {}", api.config.token))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (
        r.status(),
        serde_json::from_slice(&to_bytes(r.into_body(), 8 << 20).await.unwrap()).unwrap(),
    )
}
fn tokens(p: &Pool, i: usize, j: usize) -> Vec<String> {
    if let Some(s) = &p.multi_asset {
        vec![s.assets[i].token.clone(), s.assets[j].token.clone()]
    } else {
        let t = [&p.token0, &p.token1];
        vec![t[i].clone(), t[j].clone()]
    }
}

#[tokio::test]
async fn curve_ng_erc4626_wire_snapshots_quote_original_token_deltas() {
    use xone_domain::{
        curve_ng_state::{Erc4626Rate, ERC4626_ADAPTER},
        wire_conversion::{snapshot_from_proto, snapshot_to_proto},
    };

    let local: Option<Value> = std::env::var("XONE_CURVE_NG_ROUTER_CASE")
        .ok()
        .map(|value| serde_json::from_str(&value).unwrap());
    let (api, mut snapshot) = setup_with(|config| {
        if let Some(case) = &local {
            let chain = config
                .chains
                .iter_mut()
                .find(|c| c.key == "evm:31337")
                .unwrap();
            chain.genesis_hash = case["genesis"].as_str().unwrap().into();
            chain.rpc_urls = vec![case["rpc"].as_str().unwrap().into()];
            config
                .api
                .curve_ng_execution
                .entry(chain.key.clone())
                .or_default()
                .insert(
                    case["pool"]["address"].as_str().unwrap().into(),
                    case["executor"].as_str().unwrap().into(),
                );
        }
    });
    let golden: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-ng-erc4626-state.json"
    ))
    .unwrap();
    let fixture = local.as_ref().unwrap_or(&golden);
    let coins = fixture["pool"]["coins"].as_array().unwrap();
    let steps = fixture["steps"].as_array().unwrap();
    let digest = "6".repeat(64);
    let addresses: Vec<_> = coins
        .iter()
        .map(|coin| coin.as_str().unwrap().to_ascii_lowercase())
        .collect();
    for step in steps {
        let block = &step["snapshot"];
        let timestamp = block["timestamp"].as_u64().unwrap();
        snapshot.reference.block.number_or_slot = block["number"].as_u64().unwrap();
        snapshot.reference.block.hash = block["hash"].as_str().unwrap().to_ascii_lowercase();
        snapshot.reference.block.timestamp_ms = timestamp * 1000;
        if let Some(parent) = block["parent_hash"].as_str() {
            snapshot.reference.block.parent_hash = parent.into();
        }
        let mut ng = step["state"].clone();
        ng["block_number"] = block["number"].clone();
        ng["block_hash"] = json!(snapshot.reference.block.hash);
        ng["offpeg_fee_multiplier"] = step["offpeg_fee_multiplier"].clone();
        for field in ["ma_exp_time", "d_ma_time"] {
            ng[field] = json!(ng[field].as_str().unwrap().parse::<u64>().unwrap());
        }
        let assets: Vec<_> = addresses.iter().enumerate().map(|(index, coin)| json!({
            "token":coin,
            "balance":step["balances"][index],"scaling":step["rates"][index],
            "code_sha256":fixture["pool"]["token_digests"][index].as_str().unwrap_or(&digest)
        })).collect();
        let rate = Erc4626Rate {
            token_index: 2,
            underlying_token: addresses[1].clone(),
            underlying_code_sha256: assets[1]["code_sha256"].as_str().unwrap().into(),
            share_decimals: 18,
            underlying_decimals: 6,
            converted_assets: step["converted_assets"].as_str().unwrap().parse().unwrap(),
        };
        ng["erc4626_rates"] = json!([rate]);
        let pool: Pool = serde_json::from_value(json!({
            "chain_key":"evm:31337","pool_id":fixture["pool"]["address"].as_str().unwrap_or("0x000000000000000000000000000000000000000f"),
            "protocol":"curve-stableswap-ng","adapter_version":ERC4626_ADAPTER,"token_behavior":"standard",
            "token0":assets[0]["token"],"token1":assets[1]["token"],"reserve0":assets[0]["balance"],"reserve1":assets[1]["balance"],
            "fee_numerator":step["fee"].as_str().unwrap().parse::<u64>().unwrap(),"fee_denominator":10_000_000_000u64,
            "multi_asset":{"assets":assets,"code_sha256":fixture["pool"]["digest"].as_str().unwrap_or(&digest),"vault":"","vault_code_sha256":"","pool_id":"","weights":[],
                "amplification":step["amp"],"admin_fee":5_000_000_000u64,"curve_ng":ng}
        })).unwrap();
        let pair = tokens(
            &pool,
            step["index_in"].as_u64().unwrap() as usize,
            step["index_out"].as_u64().unwrap() as usize,
        );
        install(&api, &mut snapshot, vec![pool]);
        let mut wire = snapshot_to_proto(&snapshot).unwrap();
        assert_eq!(snapshot_from_proto(wire.clone()).unwrap(), snapshot);
        let rate_wire = &mut wire.pools[0]
            .multi_asset
            .as_mut()
            .unwrap()
            .curve_ng
            .as_mut()
            .unwrap()
            .erc4626_rates[0];
        assert_eq!(rate_wire.token_index, Some(2));
        rate_wire.underlying_decimals = None;
        assert!(snapshot_from_proto(wire).is_err());
        let mut request = json!({
                "chainKey":"evm:31337","kind":"EXACT_IN","sellToken":pair[0],"buyToken":pair[1],
                "sellAmount":step["input"],"slippageBps":0,"verification":"FAST",
                "constraints":{"maxHops":1}
        });
        let (status, quote) = call(&api, "/v1/quote", request.clone()).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["grossBuyAmount"], step["token_deltas"]["received"]);
        if let Some(case) = &local {
            request["caller"] = case["sender"].clone();
            request["recipient"] = case["recipient"].clone();
            let (status, quote) = call(&api, "/v1/quote", request).await;
            assert_eq!(status, StatusCode::OK, "{quote}");
            let id = quote["quoteId"].as_str().unwrap();
            let (status, build) = call(&api, &format!("/v1/quotes/{id}/build"), json!({})).await;
            assert_eq!(status, StatusCode::OK, "{build}");
            assert_eq!(build["transaction"]["from"], case["sender"]);
            assert_eq!(build["transaction"]["to"], case["executor"]);
            assert_eq!(build["binding"]["sell_index"], step["index_in"]);
            assert_eq!(build["binding"]["buy_index"], step["index_out"]);
            assert_eq!(
                build["binding"]["minimum_received"],
                step["token_deltas"]["received"]
            );
            assert_eq!(build["productionReady"], false);
            println!("XONE_CURVE_NG_BUILD={build}");
        }
    }
}

fn request(pair: &[String], target: &Value, budget: Value) -> Value {
    json!({"chainKey":"evm:31337","kind":"EXACT_OUT","sellToken":pair[0],"buyToken":pair[1],"buyAmount":target,"maxSellAmount":budget,"caller":"0x000000000000000000000000000000000000dead","recipient":"0x000000000000000000000000000000000000beef","slippageBps":0,"verification":"FAST"})
}
fn record(index: usize, value: Value) {
    if let Ok(dir) = std::env::var("XONE_STABLE_API_DIR") {
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            std::path::Path::new(&dir).join(format!("case-{index}.json")),
            serde_json::to_vec_pretty(&value).unwrap(),
        )
        .unwrap();
    }
}
#[tokio::test]
async fn stable_http_targets_plans_views_and_limits_match_original_solver() {
    let f = corpus();
    let (api, mut snapshot) = setup();
    let mut seen = BTreeSet::new();
    let (mut success, mut rejected) = (0, 0);
    for (index, c) in f["cases"].as_array().unwrap().iter().enumerate() {
        let p: Pool = serde_json::from_value(c["pool"].clone()).unwrap();
        install(&api, &mut snapshot, vec![p.clone()]);
        let pair = tokens(
            &p,
            c["i"].as_u64().unwrap() as usize,
            c["j"].as_u64().unwrap() as usize,
        );
        let req = request(&pair, &c["target"], json!(MAX));
        let (status, q) = call(&api, "/v1/quote-exact-out", req.clone()).await;
        if c["expected"]["reverted"] == true {
            assert_ne!(status, StatusCode::OK, "{q}");
            record(
                index,
                json!({"index":index,"passed":false,"request":req,"response":q,"status":status.as_u16()}),
            );
            rejected += 1;
            continue;
        }
        assert_eq!(status, StatusCode::OK, "{}: {q}", p.protocol);
        assert_eq!(q["requiredSellAmount"], c["expected"]["amount_in"]);
        assert_eq!(q["grossBuyAmount"], c["target"]);
        assert_eq!(q["outputSurplus"], "0");
        let id = q["quoteId"].as_str().unwrap();
        let (_, e) = call(
            &api,
            &format!("/internal/quotes/{id}/evidence"),
            Value::Null,
        )
        .await;
        let plan: xone_execution_plan::exact_out::ExactOutPlan =
            serde_json::from_value(e["execution_plan"].clone()).unwrap();
        xone_execution_plan::exact_out::verify(&plan).unwrap();
        let mut broken = plan.clone();
        broken.allocation.routes[0].edges[0].from_token = Some(pair[0].clone());
        assert!(xone_execution_plan::exact_out::build(
            &broken.context,
            &broken.allocation,
            &broken.snapshot,
            &broken.economic_policy_hash
        )
        .is_err());
        if seen.insert(p.protocol.clone()) {
            let (_, options) = call(&api, "/v1/quote-options", Value::Null).await;
            let chain = options["chains"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["chainKey"] == "evm:31337")
                .unwrap();
            let view = &chain["protocolViews"][0];
            assert!(view["capabilities"]["quoteModes"]
                .as_array()
                .unwrap()
                .contains(&json!("EXACT_OUT")));
            assert_eq!(view["capabilities"]["executionPreparation"], false);
            assert_eq!(
                q["protocolViewIds"][format!("{}@{}", p.protocol, p.adapter_version)],
                view["viewId"]
            );
            assert_ne!(
                call(&api, &format!("/v1/quotes/{id}/build"), json!({}))
                    .await
                    .0,
                StatusCode::OK
            );
        }
        success += 1;
        let mut low = req.clone();
        let n: xone_domain::Amount = c["expected"]["amount_in"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        low["maxSellAmount"] = (n.0 - 1u8).to_string().into();
        let (low_status, low_response) = call(&api, "/v1/quote-exact-out", low.clone()).await;
        assert_ne!(low_status, StatusCode::OK);
        record(
            index,
            json!({"index":index,"passed":true,"request":req,"response":q,"evidence":e,"status":status.as_u16(),"budgetControl":{"request":low,"status":low_status.as_u16(),"response":low_response}}),
        );
    }
    assert_eq!((success, rejected), (396, 324));
    assert_eq!(seen.len(), 1);
}
#[tokio::test]
async fn stable_http_two_pool_grid_and_old_view_revocation() {
    let f = corpus();
    let (api, mut snapshot) = setup();
    for grid in f["grids"].as_array().unwrap() {
        let pools: Vec<Pool> = serde_json::from_value(grid["pools"].clone()).unwrap();
        install(&api, &mut snapshot, pools.clone());
        let pair = tokens(&pools[0], 0, 1);
        let req = request(&pair, &grid["target"], json!(MAX));
        let (status, q) = call(&api, "/v1/quote-exact-out", req).await;
        assert_eq!(status, StatusCode::OK, "{q}");
        balancer_exact_out_grid::check(grid, &pools, &pair, &q);
        let id = q["quoteId"].as_str().unwrap();
        install(&api, &mut snapshot, pools);
        let (_, e) = call(
            &api,
            &format!("/internal/quotes/{id}/evidence"),
            Value::Null,
        )
        .await;
        assert_eq!(e["snapshot_valid"], false);
        let (_, old) = call(&api, &format!("/v1/quotes/{id}/build"), json!({})).await;
        assert_eq!(old["error"], "SNAPSHOT_REORGED");
    }
}

#[tokio::test]
async fn volatile_exact_out_http_bounds_cover_only_proven_reserves() {
    for (chain, family, fixture) in [
        (
            "evm:8453",
            "aerodrome",
            include_str!("../../../test/contracts/stable-quotes.json"),
        ),
        (
            "evm:10",
            "velodrome",
            include_str!("../../../test/contracts/velodrome-v2-quotes.json"),
        ),
    ] {
        let cases: Value = serde_json::from_str(fixture).unwrap();
        let (api, mut snapshot) = setup_with(|config| config.chains[0].key = chain.into());
        snapshot.reference.block.chain_key = chain.into();
        for (kind, donation) in [("volatile", false), ("volatile", true), ("stable", false)] {
            let protocol = format!("{family}-v2-{kind}");
            let mut raw = cases["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|c| c["pool"]["protocol"] == protocol)
                .unwrap()["pool"]
                .clone();
            raw["chain_key"] = json!(chain);
            raw["fee_numerator"] = json!(30);
            if kind == "volatile" {
                raw["reserve0"] = json!("1000000");
                raw["reserve1"] = json!("2000000");
                raw["stable"]["raw_balance0"] = json!(if donation { "1000007" } else { "1000000" });
                raw["stable"]["raw_balance1"] = json!("2000000");
            }
            let pool: Pool = serde_json::from_value(raw).unwrap();
            install(&api, &mut snapshot, vec![pool.clone()]);
            for zero in [true, false] {
                let pair = tokens(&pool, usize::from(!zero), usize::from(zero));
                let target = if kind == "stable" {
                    "1000000000000000000"
                } else {
                    "1000"
                };
                let req = json!({
                    "chainKey":chain, "kind":"EXACT_OUT", "sellToken":pair[0], "buyToken":pair[1],
                    "buyAmount":target, "maxSellAmount":MAX, "slippageBps":0, "verification":"FAST"
                });
                let (status, quote) = call(&api, "/v1/quote-exact-out", req).await;
                assert_eq!(status, StatusCode::OK, "{protocol} {zero} {quote}");
                assert_eq!(quote["estimateOnly"], true);
                assert_eq!(quote["grossBuyAmount"], target);
                let quality = &quote["quality"];
                assert_eq!(quality["optimalityClaim"], "HEURISTIC_WITHIN_SCOPE");
                let bound = &quality["objectiveBound"];
                if donation || kind == "stable" {
                    assert!(bound.is_null(), "{quote}");
                    assert!(quality["graphObjectiveBound"].is_null(), "{quote}");
                    continue;
                }
                // Independently enumerate the first gross input that preserves
                // the invariant after the pool floors its input fee.
                let (x, y) = if zero {
                    (1_000_000, 2_000_000)
                } else {
                    (2_000_000, 1_000_000)
                };
                let required = (1u64..=3000)
                    .find(|&n| (x + n - n * 30 / 10000) * (y - 1000) >= x * y)
                    .unwrap();
                assert_eq!(quote["requiredSellAmount"], required.to_string());
                assert_eq!(
                    bound["scope"],
                    "RETAINED_SUPPORTED_CONSTANT_PRODUCT_PATHS_AT_SNAPSHOT"
                );
                assert_eq!(bound["candidatePaths"], 1);
                assert_eq!(bound["objective"], "REQUIRED_INPUT_LOWER_BOUND");
                let limit = bound["limitAtoms"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                assert!(limit > 0 && limit <= required);
                assert_eq!(bound["gapAtoms"], (required - limit).to_string());
            }
        }
    }
}

#[tokio::test]
async fn curve_plain2_http_estimates_exact_out_in_both_directions() {
    let (api, mut snapshot) = setup();
    let file: Value =
        serde_json::from_str(include_str!("../../../test/contracts/stable-quotes.json")).unwrap();
    for direction in [true, false] {
        let case = file["cases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|case| {
                case["pool"]["protocol"] == "curve-plain2-basic"
                    && case["zero_for_one"] == direction
                    && case["expected"]["amount_out"]
                        .as_str()
                        .is_some_and(|amount| amount != "0")
            })
            .unwrap();
        let pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
        let pair = tokens(&pool, usize::from(!direction), usize::from(direction));
        install(&api, &mut snapshot, vec![pool.clone()]);
        let target = &case["expected"]["amount_out"];
        let funded = request(&pair, target, case["input"].clone());
        let (status, quote) = call(&api, "/v1/quote-exact-out", funded.clone()).await;
        assert_eq!(status, StatusCode::OK, "{quote}");
        assert_eq!(quote["grossBuyAmount"], *target);
        let mut estimate = funded;
        estimate.as_object_mut().unwrap().remove("caller");
        estimate.as_object_mut().unwrap().remove("recipient");
        let (status, estimate) = call(&api, "/v1/quote-exact-out", estimate).await;
        assert_eq!(status, StatusCode::OK, "{estimate}");
        assert_eq!(estimate["estimateOnly"], true);
        assert_eq!(estimate["grossBuyAmount"], *target);
        assert_eq!(estimate["requiredSellAmount"], quote["requiredSellAmount"]);
        assert_eq!(estimate["routes"][0]["edges"][0]["pool_id"], pool.pool_id);
    }
}

#[tokio::test]
async fn curve_multicoin_exact_out_quote_binds_the_pool_and_input_coin() {
    let (api, mut snapshot) = setup();
    let cases: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-multi-quotes.json"
    ))
    .unwrap();
    let ng: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/curve-ng-service-state.json"
    ))
    .unwrap();
    let ng_case = ng["cases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|case| {
            let original = &case["original"];
            original["index_in"]
                .as_u64()
                .is_some_and(|index| index >= 2)
                && original["expected"]["amount_out"]
                    .as_str()
                    .is_some_and(|amount| amount != "0")
        })
        .unwrap();

    for (protocol, model) in [
        ("curve-plain3-basic", "Plain3Basic"),
        ("curve-plain4-basic", "Plain4Basic"),
        ("curve-stableswap-ng", ""),
    ] {
        let (pool, sample) = if model.is_empty() {
            let pool: Pool = serde_json::from_value(ng_case["pool"].clone()).unwrap();
            let state = pool
                .multi_asset
                .as_ref()
                .unwrap()
                .curve_ng
                .as_ref()
                .unwrap();
            snapshot.reference.block.number_or_slot = state.block_number;
            snapshot.reference.block.hash = state.block_hash.clone();
            snapshot.reference.block.timestamp_ms = state.timestamp * 1000;
            (pool, &ng_case["original"])
        } else {
            let sample = cases["cases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|case| {
                    case["model"] == model
                        && case["index_in"] == 2
                        && case["expected"]["amount_out"]
                            .as_str()
                            .is_some_and(|amount| amount != "0")
                })
                .unwrap();
            let digest = "a".repeat(64);
            let assets: Vec<_> = sample["balances"].as_array().unwrap().iter()
                .zip(sample["rates"].as_array().unwrap())
                .enumerate().map(|(index, (balance, scaling))| {
                    json!({"token":format!("0x{:040x}", index + 1),"balance":balance,"scaling":scaling,"code_sha256":digest})
                }).collect();
            let pool: Pool = serde_json::from_value(json!({
                "chain_key":"evm:31337","pool_id":"0x000000000000000000000000000000000000000f",
                "protocol":protocol,"adapter_version":format!("{protocol}/factory-1"),"token_behavior":"standard",
                "token0":assets[0]["token"],"token1":assets[1]["token"],"reserve0":assets[0]["balance"],"reserve1":assets[1]["balance"],
                "fee_numerator":sample["fee"].as_str().unwrap().parse::<u64>().unwrap(),"fee_denominator":10_000_000_000u64,
                "multi_asset":{"assets":assets,"code_sha256":digest,"vault":"","vault_code_sha256":"","pool_id":"","weights":[],
                    "amplification":sample["amp"],"admin_fee":5_000_000_000u64}
            })).unwrap();
            (pool, sample)
        };
        let pair = tokens(
            &pool,
            sample["index_in"].as_u64().unwrap() as usize,
            sample["index_out"].as_u64().unwrap() as usize,
        );
        install(&api, &mut snapshot, vec![pool.clone()]);
        let target = &sample["expected"]["amount_out"];
        let (status, quote) = call(
            &api,
            "/v1/quote-exact-out",
            request(&pair, target, sample["input"].clone()),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{protocol}: {quote}");
        assert_eq!(quote["grossBuyAmount"], *target);
        let mut plan: xone_execution_plan::exact_out::ExactOutPlan = serde_json::from_value(
            call(
                &api,
                &format!(
                    "/internal/quotes/{}/evidence",
                    quote["quoteId"].as_str().unwrap()
                ),
                Value::Null,
            )
            .await
            .1["execution_plan"]
                .clone(),
        )
        .unwrap();
        xone_execution_plan::exact_out::verify(&plan).unwrap();
        assert_eq!(
            plan.allocation.routes[0].edges[0].from_token.as_deref(),
            Some(pair[0].as_str())
        );
        assert_eq!(plan.allocation.routes[0].factory, pool.pool_id);
        plan.allocation.routes[0].factory = pair[0].clone();
        assert!(xone_execution_plan::exact_out::verify(&plan).is_err());
    }
}
