use serde_json::{json, Value};
use signed_binding::get_json;
use xone_domain::{hash, scope_hash, v2_swap, v3, Amount, Pool, Snapshot};
use xone_execution_plan::{exact_out::build, Context};
use xone_optimizer::exact_out::ExactOutAllocation;
use xone_quote_api::Api;

#[path = "mixed_pair_v3_exact_out/base_approval.rs"]
mod base_approval;
#[path = "mixed_pair_v3_exact_out/base_receipt.rs"]
mod base_receipt;
#[path = "mixed_pair_v3_exact_out/base_signed_vm.rs"]
mod base_signed_vm;
#[path = "mixed_pair_v3_exact_out/base_slipstream.rs"]
mod base_slipstream;
#[path = "support/fixture_policy.rs"]
mod fixture_policy;
#[path = "mixed_pair_v3_exact_out/lfj_v3_rpc.rs"]
mod lfj_v3_rpc;
#[path = "launch_grid/signed_binding.rs"]
mod signed_binding;

const CHAINS: [&str; 3] = ["evm:8453", "evm:10", "evm:56"];
const POLICY: &str = "MIXED_PAIR_V3_SINGLE_ROUTE_EXTERNAL_CALLBACK_FUNDING";
const BASE_TENANT: &str = "base-split-regression-test-observer";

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
    configured(pools, 2, 4)
}

fn configured(pools: Vec<Pool>, splits: usize, parts: usize) -> Api {
    let snapshot = baseline(&pools[0].chain_key);
    configured_snapshot(snapshot, pools, splits, parts, None, None)
}

fn configured_snapshot(
    snapshot: Snapshot,
    pools: Vec<Pool>,
    splits: usize,
    parts: usize,
    max_evaluations: Option<usize>,
    executor: Option<&xone_execution_plan::base_v3_split::Executor>,
) -> Api {
    let (cfg, snapshot) = snapshot_inputs(snapshot, pools, splits, parts, max_evaluations, executor);
    let api = Api::new(fixture_policy::bind(cfg)).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    api
}

fn snapshot_inputs(
    mut snapshot: Snapshot,
    pools: Vec<Pool>,
    splits: usize,
    parts: usize,
    max_evaluations: Option<usize>,
    executor: Option<&xone_execution_plan::base_v3_split::Executor>,
) -> (xone_config::ConfigSnapshot, Snapshot) {
    let chain = &pools[0].chain_key;
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "mixed-pair-v3-regression".into();
    cfg.config.chains[0].key = chain.clone();
    cfg.config.routing.max_state_age_ms = 315360000000;
    cfg.config.routing.max_splits = splits;
    cfg.config.routing.split_parts = parts;
    cfg.config.routing.max_allocation_evaluations = max_evaluations;
    cfg.config.api.quote_timeout_ms = 30000;
    let mixed = chain == AVAX && std::env::var_os("XONE_LFJ_V3_RUNTIME").is_some();
    if executor.is_some() || mixed {
        let (admin, tenant) = if mixed {
            ("lfj-regression-test-operator", lfj_v3_rpc::TENANT)
        } else {
            ("base-split-regression-test-operator", BASE_TENANT)
        };
        cfg.token = admin.into();
        cfg.config.api.auth_token.clone_from(&cfg.token);
        cfg.config.api.tenants.insert(
            "observer".into(),
            xone_config::TenantPolicy {
                auth_token: tenant.into(),
                allowed_chains: vec![chain.clone()],
                allowed_sources: vec![snapshot.source.clone()],
                allowed_liquidity_sources: vec!["local-amm".into()],
                allowed_modes: vec!["EXACT_IN".into(), "EXACT_OUT".into()],
                allowed_verifications: vec!["FAST".into()],
                quote_requests_per_minute: 60,
                quote_mode_requests_per_minute: None,
                simulation_requests_per_minute: 30,
            },
        );
    }
    if let Some(executor) = executor {
        assert_eq!(chain, BASE);
        cfg.config
            .simulation
            .allowed_targets
            .push(executor.target.clone());
        let deployments = if pools.len() == 1 && pools[0].slipstream_context.is_some() {
            if max_evaluations.is_none() {
                // The archived Slipstream grid shares one simulation bucket
                // across all Api clones: 16 * 4 builds, 8 skipped simulations,
                // 4 * 21 rejection probes and the final reorg check.
                cfg.config.api.requests_per_minute = cfg.config.api.requests_per_minute.max(157);
            }
            &mut cfg.config.api.base_slipstream_execution
        } else {
            &mut cfg.config.api.base_v3_split_execution
        };
        deployments.insert(
            BASE.into(),
            xone_config::BaseV3SplitExecutor {
                target: executor.target.clone(),
                code_sha256: executor.code_sha256.clone(),
            },
        );
    }
    if let Some(state) = pools.iter().find_map(|p| p.lfj.as_ref()) {
        let block = &mut snapshot.reference.block;
        block.number_or_slot = state.block_number;
        block.hash.clone_from(&state.block_hash);
        block.timestamp_ms = state.timestamp * 1000;
    }
    if let Some(state) = pools.iter().find_map(|p| p.pancake_bsc_lm.as_ref()) {
        let block = &mut snapshot.reference.block;
        block.number_or_slot = state.ledger.block_number;
        block.hash.clone_from(&state.ledger.block_hash);
        block.timestamp_ms = state.ledger.timestamp * 1000;
    }
    if let Some(state) = pools.iter().find_map(|p| p.slipstream_context.as_ref()) {
        let block = &mut snapshot.reference.block;
        block.number_or_slot = state.block_number;
        block.hash.clone_from(&state.block_hash);
        block.timestamp_ms = state.timestamp * 1000;
    }
    snapshot.reference.scope_hash = scope_hash(&pools).unwrap();
    let mut versions: Vec<_> = pools.iter().map(|p| &p.adapter_version).collect();
    versions.sort();
    versions.dedup();
    snapshot.reference.adapter_set_hash = hash(&versions).unwrap();
    snapshot.pools = pools;
    (cfg, snapshot)
}

fn bsc_lm() -> Pool {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/pancake-bsc4-exact-out.json"
    ))
    .unwrap();
    let mut pool: Pool = serde_json::from_value(corpus["cases"][0]["pool"].clone()).unwrap();
    pool.chain_key = "evm:56".into();
    let (token0, token1) = (address(10), address(20));
    pool.token0.clone_from(&token0);
    pool.token1.clone_from(&token1);
    let ledger = &mut pool.pancake_bsc_lm.as_mut().unwrap().ledger;
    ledger.core.factory = v3::PANCAKE_V3_BSC_FACTORY.into();
    ledger.core.factory_code_sha256 = v3::PANCAKE_V3_BSC_FACTORY_SHA256.into();
    let chef = &mut ledger.master_chef;
    chef.pool_token0 = token0;
    chef.pool_token1 = token1;
    chef.address = "0x556b9306565093c855aea9ae92a594704c2cd59e".into();
    chef.code_sha256 = "00995b24b10370a4827f027d75a5e670dd0fba0e2bf67da3d39f718bced9e217".into();
    ledger.lm.master_chef.clone_from(&chef.address);
    pool
}

fn align_pair(pair: &mut Pool, lm: &Pool) {
    let ledger = &lm.pancake_bsc_lm.as_ref().unwrap().ledger;
    let swap = pair.v2.as_mut().unwrap().swap.as_mut().unwrap();
    swap.bank_block_number = ledger.block_number;
    swap.bank_block_hash.clone_from(&ledger.block_hash);
    swap.bank_unix_timestamp = ledger.timestamp;
    swap.block_timestamp_last = u32::try_from(ledger.timestamp - 2).unwrap();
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
        caller: req["caller"].as_str().unwrap().into(),
        recipient: address(52),
        deadline_ms: 1,
        slippage_bps: 0,
    };
    let mut allocation: ExactOutAllocation = serde_json::from_value(json!({
        "required_input":q["requiredSellAmount"],"target_output":q["buyAmount"],
        "input_budget":q["inputBudget"],"unused_input_budget":q["unusedInputBudget"],"routes":q["routes"]
    })).unwrap();
    let gross: Amount = serde_json::from_value(q["grossBuyAmount"].clone()).unwrap();
    assert!(gross >= allocation.target_output);
    allocation.gross_buy_amount = (gross > allocation.target_output).then_some(gross);
    let snapshot = serde_json::from_value(q["snapshotRef"].clone()).unwrap();
    let policy = q["economicPolicyHash"].as_str().unwrap();
    build(&context, &allocation, &snapshot, policy).unwrap();
    if allocation.gross_buy_amount.is_some() {
        let mut bad = allocation.clone();
        bad.gross_buy_amount = None;
        assert!(build(&context, &bad, &snapshot, policy).is_err());
    }
    if allocation.routes.len() == 2 {
        let branch = usize::from(
            context.sell_token < context.buy_token && allocation.routes[0].edges.len() > 1,
        );
        for change in 0..5 {
            let mut bad = allocation.clone();
            let other = &allocation.routes[1];
            let route = &mut bad.routes[0];
            match change {
                0 => route.edges[branch].pool_id = other.edges[branch].pool_id.clone(),
                1 if route.factory == other.factory => route.factory = factory.into(),
                1 => route.factory = other.factory.clone(),
                2 => route.edges[branch].zero_for_one = !route.edges[branch].zero_for_one,
                3 => route.edges[branch].pool_id = factory.into(),
                _ => *route = other.clone(),
            }
            assert!(
                build(&context, &bad, &snapshot, policy).is_err(),
                "split change {change}"
            );
        }
        let mut bad = context;
        bad.caller = factory.into();
        assert!(build(&bad, &allocation, &snapshot, policy).is_err());
        return;
    }
    for change in 0..5 {
        let mut bad = allocation.clone();
        let r = &mut bad.routes[0];
        match change {
            0 => r.factory = factory.into(),
            1 => {
                // LFJ X/Y order comes from the snapshot, not address order.
                let index = if r.edges[1].protocol == xone_domain::lfj::PROFILE {
                    assert_eq!(r.edges[0].protocol, "uniswap-v3");
                    0
                } else {
                    1
                };
                r.edges[index].zero_for_one = !r.edges[index].zero_for_one;
            }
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

// Single price interval, both directions. Round the price movement first,
// then round the input delta and finally gross up for the pool fee.
fn concentrated_input(pool: &Pool, reverse: bool, out: u64) -> u64 {
    use num_bigint::BigUint;
    use num_traits::ToPrimitive;
    let (core, fee) = if let Some(state) = &pool.slipstream_context {
        (&state.core, u64::from(state.view_swap_fee))
    } else if let Some(state) = &pool.pancake_bsc_lm {
        (&state.ledger.core, pool.fee_numerator)
    } else {
        (pool.v3.as_ref().unwrap(), pool.fee_numerator)
    };
    let price = &core.sqrt_price_x96.0;
    let liquidity = &core.liquidity.0;
    let q = BigUint::from(1u8) << 96usize;
    let ceil = |n: BigUint, d: &BigUint| (n + d - 1u8) / d;
    let scaled = &q * liquidity;
    let net = if reverse {
        let next = ceil(&scaled * price, &(&scaled - price * out));
        ceil((next - price) * liquidity, &q)
    } else {
        let delta = ceil(&q * out, liquidity);
        ceil(&scaled * &delta, &(price * (price - &delta)))
    };
    (u128::from(net.to_u64().unwrap()) * 1_000_000)
        .div_ceil(u128::from(1_000_000 - fee))
        .try_into()
        .unwrap()
}

const BASE: &str = "evm:8453";
const SLIP_FACTORY: &str = "0x5e7bb104d84c7cb9b682aac2f3d509f5f406809a";
const SLIP_ORDERED: &str = "BASE_SLIPSTREAM_ORDERED_ROUTES_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING";

fn slipstream() -> Pool {
    let corpus: Value = serde_json::from_str(include_str!(
        "../../../test/contracts/slipstream-exact-out.json"
    ))
    .unwrap();
    // Keep the contract's dynamic fee, observations and ledger. Rebind
    // the local deployment and identities for synthetic Base path tests.
    let mut pool: Pool = serde_json::from_value(corpus["cases"][72]["pool"].clone()).unwrap();
    pool.chain_key = BASE.into();
    pool.token0 = address(10);
    pool.token1 = address(20);
    let state = pool.slipstream_context.as_mut().unwrap();
    state.core.implementation = "0xec8e5342b19977b4ef8892e02d8daecfa1315831".into();
    state.core.code_sha256 =
        "7fa75bb1ddfc1d399be748d957471bb8246b0bc09e19dd057b666eecb1dd93c2".into();
    state.core.factory = SLIP_FACTORY.into();
    state.core.factory_code_sha256 =
        "29a4d3127bb351bd76ca8a358395d1fab8e78e412e2a6bd126b929fe848354b6".into();
    state.swap_fee_module.factory = SLIP_FACTORY.into();
    state.unstaked_fee_module.factory = SLIP_FACTORY.into();
    state.view_origin = address(51);
    state.origins[0].origin = address(51);
    assert_eq!(state.view_swap_fee, 100);
    pool
}

async fn check_context_path(first: Pool, peer: Pool) -> Api {
    let chain = &first.chain_key;
    let pair = peer.v2.is_some() || peer.stable.is_some();
    let path = api(vec![first.clone(), peer.clone()]);
    let peer_input = |reverse, out| {
        if pair {
            pair_input(chain, reverse, out)
        } else if peer.slipstream_context.is_some() {
            concentrated_input(&peer, reverse, out)
        } else {
            v3_input(out)
        }
    };
    for reverse in [false, true] {
        let mut req = request(chain, reverse);
        if let Some(state) = &first.slipstream_context {
            req["caller"] = json!(state.view_origin);
        }
        req[if reverse { "buyToken" } else { "sellToken" }] = json!(first.token0);
        req[if reverse { "sellToken" } else { "buyToken" }] = json!(peer.token1);
        let (input, mid) = if reverse {
            let mid = concentrated_input(&first, true, 1000);
            (peer_input(true, mid), mid)
        } else {
            let mid = peer_input(false, 1000);
            (concentrated_input(&first, false, mid), mid)
        };
        req["maxSellAmount"] = json!(input.to_string());
        let quote = path
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        if !reverse {
            check_combination_options(&path, &quote).await;
        }
        assert_eq!(quote["requiredSellAmount"], input.to_string());
        assert_eq!(quote["unusedInputBudget"], "0");
        let route = &quote["routes"][0];
        assert_eq!(
            route["amounts"],
            json!([input.to_string(), mid.to_string(), "1000"])
        );
        assert_eq!(
            route["edges"][usize::from(reverse)]["pool_id"],
            first.pool_id
        );
        let policy = if first.slipstream_context.is_some() {
            if peer.slipstream_context.is_some() {
                assert_eq!(route["factory"], SLIP_FACTORY);
            } else {
                assert_eq!(route["factory"], "");
                check_plan(&req, &quote, SLIP_FACTORY);
            }
            "BASE_SLIPSTREAM_SINGLE_ROUTE_ORIGIN_BOUND_EXTERNAL_CALLBACK_FUNDING"
        } else if pair {
            check_plan(&req, &quote, v3::PANCAKE_V3_BSC_FACTORY);
            POLICY
        } else {
            assert_eq!(route["factory"], v3::PANCAKE_V3_BSC_FACTORY);
            "SIMPLE_PATH_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING"
        };
        for protocol in [&first.protocol, &peer.protocol] {
            assert_eq!(quote["quality"]["pathPolicy"][protocol.as_str()], policy);
        }
        req["maxSellAmount"] = json!((input - 1).to_string());
        assert_eq!(
            path.quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .unwrap_err()
                .0,
            "EXACT_OUT_MAX_INPUT"
        );
    }
    path
}

#[tokio::test]
async fn base_slipstream_paths_match_both_directions_and_all_peers() {
    let [mut pair, cl] = pools(BASE);
    pair.token0 = address(20);
    pair.token1 = address(30);
    let first = slipstream();
    let mut other = first.clone();
    other.pool_id = address(105);
    other.token0 = address(20);
    other.token1 = address(30);
    let state = other.slipstream_context.as_mut().unwrap();
    state.gauge = address(106);
    state.voter_gauge = address(106);
    for peer in [pair, cl, other] {
        check_context_path(first.clone(), peer).await;
    }
}

#[tokio::test]
async fn base_slipstream_rejects_unknown_origin_bad_code_and_aliases() {
    let [_, cl] = pools(BASE);
    for change in 0..5 {
        let mut first = slipstream();
        let mut req = request(BASE, false);
        let state = first.slipstream_context.as_mut().unwrap();
        match change {
            0 => req["caller"] = json!(address(53)),
            1 => state.core.factory_code_sha256 = "f".repeat(64),
            2 => state.core.implementation_code_sha256 = "f".repeat(64),
            3 => state.core.code_sha256 = "f".repeat(64),
            _ => req["recipient"] = json!(state.swap_fee_module.address),
        }
        assert!(
            api(vec![first, cl.clone()])
                .quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .is_err(),
            "change {change}"
        );
    }
}

fn base_archive(
    parts: usize,
    max_evaluations: Option<usize>,
    executor: Option<&xone_execution_plan::base_v3_split::Executor>,
) -> (Api, [Pool; 2], Value) {
    use sha2::{Digest, Sha256};
    let prestate: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("XONE_BASE_PRESTATE").unwrap()).unwrap(),
    )
    .unwrap();
    let load = |name: &str| -> (Pool, Value) {
        let path = std::path::PathBuf::from(std::env::var_os("XONE_GRID_REPORTS").unwrap())
            .join(name)
            .join("report.json");
        let report: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let body = &report["parser_baseline"]["body"];
        let block = &body["reference"]["block"];
        assert_eq!(block["number_or_slot"], 63180533);
        assert_eq!(block["hash"], prestate["expected_block_hash"]);
        (
            serde_json::from_value(body["pools"][0].clone()).unwrap(),
            block.clone(),
        )
    };
    let (first, block) = load("base-aerodrome-slipstream");
    let (mut other, other_block) = load("base-uniswap-v3");
    assert_eq!(block, other_block);
    let mut snapshot = baseline(BASE);
    snapshot.reference.block = serde_json::from_value(block.clone()).unwrap();
    assert_eq!(
        (&first.token0, &first.token1),
        (&other.token0, &other.token1)
    );
    let core = other.v3.as_mut().unwrap();
    let factory = prestate["deployments"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["address"] == core.factory)
        .unwrap();
    let code = hex::decode(
        factory["code"]
            .as_str()
            .unwrap()
            .strip_prefix("0x")
            .unwrap(),
    )
    .unwrap();
    let digest = hex::encode(Sha256::digest(code));
    assert!(core.factory_code_sha256.is_empty() || core.factory_code_sha256 == digest);
    core.factory_code_sha256 = digest;
    let api = configured_snapshot(
        snapshot,
        vec![first.clone(), other.clone()],
        2,
        parts,
        max_evaluations,
        executor,
    );
    (api, [first, other], block)
}

#[tokio::test]
#[ignore = "requires XONE_GRID_REPORTS and XONE_BASE_PRESTATE from Base 63180533"]
async fn archived_base_slipstream_and_uniswap_v3_beat_both_single_routes() {
    let (api, [first, other], block) = base_archive(8, None, None);
    for (target, expected, output) in [
        (
            1_500_000_000,
            902_087_142_039_194_866,
            "XONE_BASE_SPLIT_OUTPUT",
        ),
        (
            2_000_000_000,
            1_202_841_621_317_102_098,
            "XONE_BASE_LARGE_OUTPUT",
        ),
    ] {
        verify_base_split(&api, [&first, &other], &block, target, expected, output).await;
    }
    export_options(&api, "base").await;
}

// The two pinned pools have no initialized tick between the starting
// price and any of these fills. Round the net input before moving Q96.
fn base_output(pool: &Pool, reverse: bool, input: u64) -> u64 {
    use num_bigint::BigUint;
    let (core, fee) = match &pool.slipstream_context {
        Some(state) => (&state.core, u64::from(state.view_swap_fee)),
        None => (pool.v3.as_ref().unwrap(), pool.fee_numerator),
    };
    let p = &core.sqrt_price_x96.0;
    let l = &core.liquidity.0;
    let q = BigUint::from(1u8) << 96usize;
    let net = BigUint::from(input) * (1_000_000 - fee) / 1_000_000u64;
    let scaled = &q * l;
    let output = if reverse {
        let delta = net * &q / l;
        &scaled * &delta / (p * (p + &delta))
    } else {
        let divisor = &scaled + net * p;
        let next = (&scaled * p + &divisor - 1u8) / divisor;
        (p - next) * l / q
    };
    output.try_into().unwrap()
}

#[tokio::test]
#[ignore = "requires XONE_GRID_REPORTS and XONE_BASE_PRESTATE from Base 63180533"]
async fn archived_base_bidirectional_split_grid() {
    check_base_grid(None, "XONE_BASE_GRID_OUTPUT").await;
}

#[tokio::test]
#[ignore = "requires Base 63180533 archives and the compiled BaseSlipstream executor"]
async fn archived_base_slipstream_single_grid() {
    base_slipstream::grid().await;
}

#[tokio::test]
#[ignore = "requires XONE_GRID_REPORTS and XONE_BASE_PRESTATE from Base 63180533"]
async fn archived_base_bidirectional_limited_grid() {
    // After two full fills there is room for five off-grid attempts before
    // reserving the remaining work for the ordinary allocation grid.
    check_base_grid(Some(12), "XONE_BASE_LIMITED_GRID_OUTPUT").await;
}

// Both the archive and the ephemeral payer stay inside the historical
// observation window, including the tighter upper tick on the USDC side.
const BASE_SAMPLES: [(bool, u64, u64, u64); 2] = [
    (
        false,
        900_000_000_000_000_000,
        1_500_000_000,
        2_000_000_000_000_000_000,
    ),
    (true, 350_000_000, 210_000_000_000_000_000, 3_000_000_000),
];

async fn check_base_grid(max_evaluations: Option<usize>, output: &str) {
    const PARTS: usize = 20;
    let compiled: Option<Value> = std::env::var_os("XONE_BASE_SPLIT_EXECUTOR_JSON")
        .map(|v| serde_json::from_str(v.to_str().unwrap()).unwrap());
    let executor = compiled
        .as_ref()
        .map(|v| serde_json::from_value(v.get("config").unwrap_or(v).clone()).unwrap());
    let (api, pools, block) = base_archive(PARTS, max_evaluations, executor.as_ref());
    let oracle = std::env::var_os("XONE_BASE_FEE_ORACLE").map(FeeOracle::start);
    let first = &pools[0];
    let mut rows = Vec::new();
    let mut missed = Vec::new();
    for (reverse, sell, buy, cap) in BASE_SAMPLES {
        for exact_out in [false, true] {
            let mut req = request(BASE, reverse);
            req["caller"] = json!(first.slipstream_context.as_ref().unwrap().view_origin);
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
                let fields = req.as_object_mut().unwrap();
                fields.remove("buyAmount");
                fields.remove("maxSellAmount");
                req["kind"] = json!("EXACT_IN");
                req["sellAmount"] = json!(sell.to_string());
                api.quote(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap()
            };
            assert_eq!(quote["snapshotRef"]["block"], block);
            let fixed = if exact_out { buy } else { sell };
            let evaluate = if exact_out {
                concentrated_input
            } else {
                base_output
            };
            let cost = |part| {
                evaluate(&pools[0], reverse, part) + evaluate(&pools[1], reverse, fixed - part)
            };
            let better = if exact_out { u64::min } else { u64::max };
            let single = better(cost(0), cost(fixed));
            let grid = (0..=PARTS)
                .map(|k| cost(fixed / PARTS as u64 * k as u64))
                .reduce(better)
                .unwrap();
            let routes = quote["routes"].as_array().unwrap();
            assert!((1..=2).contains(&routes.len()));
            let mut seen = std::collections::BTreeSet::new();
            let (mut sold, mut received) = (0u64, 0u64);
            for route in routes {
                let path = if exact_out { route } else { &route["path"] };
                assert_eq!(path["edges"].as_array().unwrap().len(), 1);
                let edge = &path["edges"][0];
                let pool = pools.iter().find(|p| edge["pool_id"] == p.pool_id).unwrap();
                assert!(seen.insert(&pool.pool_id));
                assert_eq!(edge["zero_for_one"], !reverse);
                let input = route["amount_in"].as_str().unwrap().parse::<u64>().unwrap();
                let output = route["amount_out"]
                    .as_str()
                    .unwrap()
                    .parse::<u64>()
                    .unwrap();
                assert!(input > 0 && output > 0);
                let (part, result) = if exact_out {
                    (output, input)
                } else {
                    (input, output)
                };
                assert_eq!(evaluate(pool, reverse, part), result);
                sold += input;
                received += output;
            }
            assert_eq!(quote["consumedIn"], sold.to_string());
            assert_eq!(quote["grossBuyAmount"], received.to_string());
            assert_eq!(quote["minBuyAmount"], received.to_string());
            let selected = if exact_out {
                assert_eq!(received, buy);
                assert!(sold <= cap);
                assert_eq!(quote["maxSellAmount"], sold.to_string());
                assert_eq!(quote["unusedInputBudget"], (cap - sold).to_string());
                sold
            } else {
                assert_eq!(sold, sell);
                assert_eq!(quote["refund"], "0");
                received
            };
            let quality = &quote["quality"];
            let search = &quality["allocationSearch"];
            let two_percent = cost(fixed - fixed / 50);
            println!("reverse={reverse} exact_out={exact_out} selected={selected} single={single} grid={grid} two_percent={two_percent} evaluations={}/{} exhausted={} routes={}",
                search["evaluations"], search["maxEvaluations"], search["budgetExhausted"], routes.len());
            assert_eq!(search["splitParts"], PARTS);
            if let Some(limit) = max_evaluations {
                assert_eq!(
                    quote["searchPolicyLimits"]["maxAllocationEvaluations"],
                    limit
                );
                assert_eq!(search["maxEvaluations"], limit);
                assert_eq!(search["evaluations"], limit);
                assert_eq!(search["budgetExhausted"], true);
                assert_eq!(quality["budgetExhausted"], true);
                assert_eq!(search["exhaustiveWithinGrid"], false);
                assert_eq!(search["refinementDeadlineHit"], false);
                assert_eq!(better(selected, single), selected);
            } else {
                assert_eq!(better(selected, grid), selected);
            }
            let baseline = &quote["quality"]["singleRouteBaseline"];
            let field = if exact_out {
                "requiredSellAmount"
            } else {
                "grossBuyAmount"
            };
            assert_eq!(baseline[field], single.to_string());
            assert_eq!(
                baseline["selectedRawImprovement"],
                selected.abs_diff(single).to_string()
            );
            if better(selected, two_percent) != selected {
                missed.push((reverse, exact_out, selected, two_percent));
            }
            let mut row = quote_evidence(&api, req, quote).await;
            if let Some(executor) = &executor {
                row["bound"] = base_binding(&row["plan"], &pools, executor, exact_out);
                collect_base_builds(
                    &api,
                    &mut row,
                    compiled.as_ref().and_then(|v| v["runtime"].as_str()),
                    oracle.as_ref(),
                    !reverse,
                )
                .await;
            }
            rows.push(row);
        }
    }
    if executor.is_some() {
        api.replica.suspend(BASE);
        base_post(
            &api,
            &rows.last().unwrap()["response"],
            json!({}),
            409,
            Some("SNAPSHOT_REORGED"),
        )
        .await;
    }
    if let Some(path) = std::env::var_os(output) {
        write_archive(path, &json!({"rows":rows}));
    }
    assert!(
        missed.is_empty(),
        "better feasible 98/2 allocations: {missed:?}"
    );
}

async fn collect_base_builds(
    api: &Api,
    row: &mut Value,
    runtime: Option<&str>,
    oracle: Option<&std::sync::Arc<std::sync::Mutex<FeeOracle>>>,
    check_rejections: bool,
) {
    let q = &row["response"];
    if check_rejections {
        rejected_base_builds(api, q).await;
    }
    let build = base_post(api, q, json!({}), 200, None).await;
    assert_eq!(build["binding"], row["bound"]);
    assert_eq!(
        build["executionAdapterVersion"],
        if q["routes"].as_array().unwrap().len() == 1 {
            "xone-base-slipstream/1"
        } else {
            "xone-base-v3-split/1"
        }
    );
    assert_eq!(build["routeSettlementHash"], q["routeSettlementHash"]);
    assert_eq!(build["transaction"], row["bound"]["transaction"]);
    assert_eq!(
        build["callerApproval"]["requiredInput"],
        row["bound"]["max_input"]
    );
    assert_eq!(build["callerApproval"]["status"], "UNKNOWN");
    assert_eq!(build["callerBalance"]["status"], "UNKNOWN");
    if let Some(runtime) = runtime {
        let (funding, _) = base_rpc_build(api, q, runtime, &build, false, None, None).await;
        let (simulation, _) = base_rpc_build(api, q, runtime, &build, true, None, None).await;
        if let Some(server) = oracle {
            let (fees, _) =
                base_rpc_build(api, q, runtime, &build, true, Some(server.clone()), None).await;
            row["feeBuild"] = fees;
            row["oracleCalls"] = json!(std::mem::take(&mut server.lock().unwrap().calls));
        }
        row["fundingBuild"] = funding;
        row["simulationBuild"] = simulation;
    }
    row["build"] = build;
}

async fn base_post(api: &Api, q: &Value, body: Value, status: u16, error: Option<&str>) -> Value {
    base_post_as(api, q, body, status, error, &api.config.token).await
}

async fn base_post_as(
    api: &Api,
    q: &Value,
    body: Value,
    status: u16,
    error: Option<&str>,
    token: &str,
) -> Value {
    let value = post_build_as(api, q, &body, status, error, token).await;
    if error.is_none() {
        assert_eq!(
            value["opFees"]["status"],
            if body.get("checkBaseFees").is_some() || body.get("checkBaseSigned").is_some() {
                "ESTIMATED"
            } else {
                "UNKNOWN"
            }
        );
    }
    value
}

async fn post_build_as(
    api: &Api,
    q: &Value,
    body: &Value,
    status: u16,
    error: Option<&str>,
    token: &str,
) -> Value {
    use axum::{
        body::{to_bytes, Body},
        http::Request,
    };
    use tower::ServiceExt;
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
    let actual = response.status().as_u16();
    let mut value: Value =
        serde_json::from_slice(&to_bytes(response.into_body(), 4 << 20).await.unwrap()).unwrap();
    if let Some(wire) = body["checkBaseSigned"]["signedTransaction"].as_str() {
        assert!(
            !value.to_string().contains(&wire[2..]),
            "response exposed signed bytes"
        );
    }
    assert_eq!(actual, status, "build error: {}", value["error"]);
    if let Some(code) = error {
        assert_eq!(value["error"], code);
        assert!(value.get("transaction").is_none());
    } else {
        let hash = value.as_object_mut().unwrap().remove("buildHash").unwrap();
        assert_eq!(hash, xone_domain::hash(&value).unwrap());
        value["buildHash"] = hash;
        for key in [
            "quoteId",
            "quoteViewId",
            "planHash",
            "snapshotRef",
            "executionBindingHash",
        ] {
            assert_eq!(value[key], q[key]);
        }
        for key in [
            "ready",
            "verified",
            "signed",
            "submitted",
            "productionReady",
            "independentExecutionVerified",
        ] {
            assert_eq!(value[key], false);
        }
        assert_eq!(value["requiresSignature"], true);
    }
    value
}

fn base_fee_request() -> Value {
    json!({"gasLimit":"600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"})
}

async fn rejected_base_builds(api: &Api, q: &Value) {
    base_post(
        api,
        q,
        json!({"checkBaseFees":base_fee_request()}),
        422,
        Some("PREPARATION_RPC_NOT_CONFIGURED"),
    )
    .await;
    base_post(
        api,
        q,
        json!({"checkBaseSimulation":true}),
        422,
        Some("PREPARATION_RPC_NOT_CONFIGURED"),
    )
    .await;
    base_post(
        api,
        q,
        json!({"checkBaseFunding":true}),
        422,
        Some("PREPARATION_RPC_NOT_CONFIGURED"),
    )
    .await;
    for body in [
        json!({"checkBaseFees":null}),
        json!({"checkBaseFees":["600000","7","5"]}),
        json!({"checkBaseFees":{"gasLimit":600000,"maxFeePerGas":"7","maxPriorityFeePerGas":"5"}}),
        json!({"checkBaseFees":{"gasLimit":"0600000","maxFeePerGas":"7","maxPriorityFeePerGas":"5"}}),
        json!({"checkBaseFees":base_fee_request(),"checkBaseSimulation":true}),
        json!({"checkBaseFees":base_fee_request(),"checkBaseFunding":true}),
        json!({"checkBaseFees":base_fee_request(),"checkEvmSimulation":true}),
        json!({"checkBaseFees":base_fee_request(),"executionSelectionHash":"a".repeat(64)}),
        json!({"checkEvmSimulation":true}),
        json!({"checkBaseFunding":true,"checkEvmSimulation":true}),
        json!({"checkBaseFunding":true,"sharedDagCandidateHash":"a".repeat(64)}),
        json!({"checkBaseSimulation":true,"checkBaseFunding":true}),
        json!({"checkBaseSimulation":true,"checkEvmSimulation":true}),
        json!({"checkBaseSimulation":true,"executionSelectionHash":"a".repeat(64)}),
    ] {
        base_post(api, q, body, 400, Some("INVALID_BUILD_REQUEST")).await;
    }
    for missing in [true, false] {
        let mut disabled = api.clone();
        let config = &mut std::sync::Arc::make_mut(&mut disabled.config).config;
        if missing {
            // Keeping the wrong adapter enabled must not bypass dispatch.
            if q["routes"].as_array().unwrap().len() == 1 {
                config.api.base_v3_split_execution =
                    std::mem::take(&mut config.api.base_slipstream_execution);
            } else {
                config.api.base_slipstream_execution =
                    std::mem::take(&mut config.api.base_v3_split_execution);
            }
        } else {
            config.simulation.allowed_targets.clear();
        }
        // With no split adapter the default exact-in path still calls simulation::verify.
        let default_error = if missing && q["kind"] == "EXACT_IN" {
            "INDEPENDENT_SIMULATION_UNAVAILABLE"
        } else {
            "EXECUTION_ADAPTER_UNSUPPORTED"
        };
        base_post(&disabled, q, json!({}), 422, Some(default_error)).await;
        base_post(
            &disabled,
            q,
            json!({"checkBaseFunding":true}),
            422,
            Some("EXECUTION_ADAPTER_UNSUPPORTED"),
        )
        .await;
    }
}

// Start once before quotes acquire a deadline. Preserve the actual oracle inputs
// so the independent ethers encoder can check them after the grid is exported.
struct FeeOracle {
    child: std::process::Child,
    output: std::io::BufReader<std::process::ChildStdout>,
    calls: Vec<Value>,
}

impl FeeOracle {
    fn start(script: std::ffi::OsString) -> std::sync::Arc<std::sync::Mutex<Self>> {
        use std::process::{Command, Stdio};
        let mut child = Command::new("node")
            .arg(script)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let output = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut server = Self {
            child,
            output,
            calls: Vec::new(),
        };
        assert_eq!(server.read(), json!({"ready":true}));
        std::sync::Arc::new(std::sync::Mutex::new(server))
    }

    fn read(&mut self) -> Value {
        use std::io::BufRead;
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    }

    fn call(&mut self, data: &Value) -> Value {
        use std::io::Write;
        writeln!(
            self.child.stdin.as_mut().unwrap(),
            "{}",
            json!({"data":data})
        )
        .unwrap();
        let result = self.read()["result"].clone();
        assert_eq!(result.as_str().unwrap().len(), 66);
        self.calls.push(json!({"data":data,"result":result}));
        result
    }
}

impl Drop for FeeOracle {
    fn drop(&mut self) {
        self.child.stdin.take();
        let status = self.child.wait().unwrap();
        if !std::thread::panicking() {
            assert!(status.success());
        }
    }
}

// Only the pool archive is historical. Funding and executor deployment are local fixtures.
async fn base_rpc_build(
    api: &Api,
    q: &Value,
    runtime: &str,
    build: &Value,
    simulate: bool,
    oracle: Option<std::sync::Arc<std::sync::Mutex<FeeOracle>>>,
    signer: Option<(&secp256k1::SecretKey, &Value)>,
) -> (Value, Option<Value>) {
    base_rpc_observation(api, q, (runtime, None), build, simulate, oracle, signer).await
}

async fn base_rpc_observation(
    api: &Api,
    q: &Value,
    (runtime, wallet): (&str, Option<&Value>),
    build: &Value,
    simulate: bool,
    oracle: Option<std::sync::Arc<std::sync::Mutex<FeeOracle>>>,
    signer: Option<(&secp256k1::SecretKey, &Value)>,
) -> (Value, Option<Value>) {
    use axum::{routing::post, Json, Router};
    use std::sync::{
        atomic::{AtomicU8, Ordering},
        Arc,
    };
    let target = build["transaction"]["to"].as_str().unwrap().to_owned();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut checked = api.clone();
    let chain = &mut std::sync::Arc::make_mut(&mut checked.config).config.chains[0];
    chain.rpc_urls = vec![format!("http://{}", listener.local_addr().unwrap())];
    let genesis = match wallet {
        Some(w) => w["genesis"].as_str().unwrap().to_owned(),
        None => format!("0x{}", "ab".repeat(32)),
    };
    chain.genesis_hash = genesis.clone();
    let block = &q["snapshotRef"]["block"];
    let hash = block["hash"].clone();
    let number = format!("0x{:x}", block["number_or_slot"].as_u64().unwrap());
    let deposit = base_deposit(&hash, &number);
    let header = json!({"number":number,"hash":hash,"parentHash":block["parent_hash"],
        "transactions":[deposit["hash"]],
        "timestamp":format!("0x{:x}",block["timestamp_ms"].as_u64().unwrap()/1000),
        "stateRoot":format!("0x{}","cd".repeat(32)), "baseFeePerGas":"0x3", "gasLimit":"0x1c9c380"});
    let header = wallet.map_or(header, |w| w["header"].clone());
    let runtime = runtime.to_owned();
    let caller = q["executionBinding"]["caller"].clone();
    let owner_word = format!("{:0>64}", &caller.as_str().unwrap()[2..]);
    let allowance_call = format!("0xdd62ed3e{owner_word}{:0>64}", &target[2..]);
    let balance_call = format!("0x70a08231{owner_word}");
    let token = q["executionBinding"]["sellToken"].clone();
    let spent: u128 = q["consumedIn"].as_str().unwrap().parse().unwrap();
    let required: u128 = build["binding"]["max_input"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(spent <= required);
    let received: u128 = q["grossBuyAmount"].as_str().unwrap().parse().unwrap();
    let balance = wallet.map_or(required, |w| {
        w["balance"].as_str().unwrap().parse().unwrap()
    });
    let allowance = if let Some(w) = wallet {
        w["allowance"].as_str().unwrap().parse::<u128>().unwrap()
    } else if simulate || q["kind"] == "EXACT_OUT" {
        required
    } else {
        0
    };
    let fees = oracle.is_some();
    let nonce = wallet
        .map_or("0x9", |w| w["nonce"].as_str().unwrap())
        .to_owned();
    let native = if let Some(w) = wallet {
        w["nativeBalance"].as_str().unwrap().parse::<u64>().unwrap()
    } else if q["kind"] == "EXACT_OUT" {
        100_000_000u64
    } else {
        // Covers the L2 execution cap (600000 * 7), but not the total estimate.
        5_000_000
    };
    let data = &build["transaction"]["data"];
    let tx = if fees {
        json!({"type":"0x2","chainId":"0x2105","nonce":nonce,"gas":"0x927c0","value":"0x0",
               "maxFeePerGas":"0x7","maxPriorityFeePerGas":"0x5","from":caller,"to":target,
               "data":data,"accessList":[]})
    } else {
        json!({"from":caller,"to":target,"value":"0x0","gas":"0x4c4b40","data":data})
    };
    const ORACLE: &str = "0x420000000000000000000000000000000000000f";
    let fee_calls = Arc::new(std::sync::Mutex::new(Vec::new()));
    let observed_fees = fee_calls.clone();
    const CALL: u8 = 1;
    const GAS: u8 = 2;
    const GAS_CONTROL: u8 = 4;
    const LATEST: u8 = 8;
    const CALL_CONTROL: u8 = 16;
    let seen = Arc::new(AtomicU8::new(0));
    let observed = seen.clone();
    let signed_calls = signer.is_some();
    let forbidden = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let forbidden_rpc = forbidden.clone();
    let stub = Router::new().route(
        "/",
        post(move |Json(req): Json<Value>| async move {
            if signed_calls {
                let body = req.to_string();
                assert!(
                    !forbidden_rpc
                        .lock()
                        .unwrap()
                        .iter()
                        .any(|wire| body.contains(wire)),
                    "signed bytes sent to RPC"
                );
            }
            let params = &req["params"];
            let mut response = json!({"jsonrpc":"2.0","id":req["id"]});
            if matches!(
                req["method"].as_str(),
                Some("eth_getBalance" | "eth_getTransactionCount")
            ) || params[0]["to"] == ORACLE
            {
                assert!(fees);
                assert_eq!(params[1]["requireCanonical"], true);
                assert_eq!(params[1]["blockHash"].as_str().unwrap().len(), 66);
                observed_fees.lock().unwrap().push((
                    req["method"].clone(),
                    params[0].clone(),
                    params[1]["blockHash"] == hash,
                ));
            }
            response["result"] = match req["method"].as_str().unwrap() {
                "eth_chainId" => json!("0x2105"),
                "eth_getTransactionByBlockHashAndIndex" if signed_calls => {
                    assert_eq!(params, &json!([hash, "0x0"]));
                    deposit
                }
                "eth_getBlockByNumber" if params[0] == "0x0" => {
                    json!({"number":"0x0","hash":genesis})
                }
                "eth_getBlockByNumber" if params[0] == number => header,
                "eth_getBlockByNumber" if params[0] == "latest" => {
                    observed.fetch_or(LATEST, Ordering::Relaxed);
                    header
                }
                "eth_getCode"
                | "eth_call"
                | "eth_estimateGas"
                | "eth_getBalance"
                | "eth_getTransactionCount"
                    if params[1]["blockHash"] != hash =>
                {
                    if req["method"] == "eth_estimateGas" || params[0]["to"] == target {
                        assert_eq!(params[0], tx);
                        assert_eq!(params[1]["requireCanonical"], true);
                        assert_eq!(params[1]["blockHash"].as_str().unwrap().len(), 66);
                        let control = if req["method"] == "eth_estimateGas" {
                            GAS_CONTROL
                        } else {
                            CALL_CONTROL
                        };
                        observed.fetch_or(control, Ordering::Relaxed);
                    }
                    response["error"] = json!({"code":-32000,"message":"header not found"});
                    return Json(response);
                }
                method => {
                    assert_eq!(params[1], json!({"blockHash":hash,"requireCanonical":true}));
                    match method {
                        "eth_getBalance" if params[0] == caller => json!(format!("0x{native:x}")),
                        "eth_getTransactionCount" if params[0] == caller => json!(nonce),
                        "eth_call" if params[0]["to"] == ORACLE => {
                            let data = &params[0]["data"];
                            assert_eq!(params[0], json!({"from":caller,"to":ORACLE,"data":data}));
                            oracle.as_ref().unwrap().lock().unwrap().call(data)
                        }
                        "eth_getCode" if params[0] == target => json!(runtime),
                        "eth_getCode" if params[0] == caller => json!("0x"),
                        "eth_call" if params[0] == tx => {
                            observed.fetch_or(CALL, Ordering::Relaxed);
                            json!(format!("0x{spent:064x}{received:064x}"))
                        }
                        "eth_estimateGas" if params[0] == tx => {
                            observed.fetch_or(GAS, Ordering::Relaxed);
                            json!("0x7a120")
                        }
                        "eth_call" if params[0]["to"] == token && params[0]["from"] == caller => {
                            let amount = if params[0]["data"] == allowance_call {
                                allowance
                            } else {
                                assert_eq!(params[0]["data"], balance_call);
                                balance
                            };
                            json!(format!("0x{amount:064x}"))
                        }
                        _ => panic!("unexpected RPC {method}"),
                    }
                }
            };
            Json(response)
        }),
    );
    let server = tokio::spawn(async move { axum::serve(listener, stub).await.unwrap() });
    let request = if fees {
        json!({"checkBaseFees":base_fee_request()})
    } else if simulate {
        json!({"checkBaseSimulation":true})
    } else {
        json!({"checkBaseFunding":true})
    };
    if fees && allowance < required {
        let error = base_post(
            &checked,
            q,
            request,
            422,
            Some("BASE_V3_SPLIT_FUNDING_REQUIRED"),
        )
        .await;
        assert!(fee_calls.lock().unwrap().is_empty());
        assert_eq!(seen.load(Ordering::Relaxed), 0);
        server.abort();
        return (error, None);
    }
    let funding = if signed_calls {
        Some(base_post(&checked, q, json!({"checkBaseFunding":true}), 200, None).await)
    } else {
        None
    };
    let result = base_post(&checked, q, request, 200, None).await;
    if let Some(observation) = &funding {
        assert_eq!(observation["callerApproval"]["status"], "SUFFICIENT");
        for field in [
            "bindingHash",
            "transaction",
            "callerApproval",
            "callerBalance",
        ] {
            assert_eq!(observation[field], result[field]);
        }
    }
    if fees {
        let calls = fee_calls.lock().unwrap();
        assert_eq!(calls.len(), 8);
        for pair in calls.chunks_exact(2) {
            assert!(!pair[0].2 && pair[1].2);
            assert_eq!(pair[0].0, pair[1].0);
            assert_eq!(pair[0].1, pair[1].1);
        }
        let estimate = &result["opFees"]["estimate"];
        assert_eq!(estimate["nativeBalance"], native.to_string());
        assert_eq!(
            estimate["nativeBalanceCoversEstimate"],
            wallet.is_some() || q["kind"] == "EXACT_OUT"
        );
        assert_eq!(estimate["operatorFee"], "50000017");
    }
    if simulate {
        assert_eq!(
            seen.load(Ordering::Relaxed),
            CALL | GAS | CALL_CONTROL | GAS_CONTROL | LATEST
        );
        let sim = &result["baseSimulation"];
        assert_eq!(sim["status"], "SUCCEEDED");
        assert_eq!(sim["spent"], q["consumedIn"]);
        assert_eq!(sim["received"], q["grossBuyAmount"]);
        assert_eq!(sim["blockHash"], block["hash"]);
        assert_eq!(
            sim["latest"],
            json!({"number":block["number_or_slot"],"hash":block["hash"],"isSnapshot":true})
        );
        assert_eq!(sim["gasEstimate"]["estimatedBaseFee"], "1500000");
    } else {
        assert_eq!(seen.load(Ordering::Relaxed), 0);
        assert!(result.get("baseSimulation").is_none());
        if allowance == 0 && wallet.is_none() {
            let skipped =
                base_post(&checked, q, json!({"checkBaseSimulation":true}), 200, None).await;
            assert_eq!(seen.load(Ordering::Relaxed), LATEST);
            let sim = &skipped["baseSimulation"];
            assert_eq!(sim["status"], "SKIPPED");
            assert_eq!(sim["reason"], "INSUFFICIENT_FUNDING");
            for key in ["spent", "received", "gasEstimate"] {
                assert_eq!(sim.get(key), Some(&Value::Null));
            }
        }
    }
    let execution = match signer {
        Some((key, req)) => {
            verify_base_signed(
                &checked,
                req,
                q,
                funding.as_ref().unwrap(),
                &result,
                key,
                &forbidden,
            )
            .await
        }
        None => None,
    };
    server.abort();
    assert_eq!(result["binding"], build["binding"]);
    assert_eq!(result["transaction"], build["transaction"]);
    assert_eq!(result["deploymentVerified"], true);
    assert_eq!(
        result["callerBalance"]["observedBalance"],
        balance.to_string()
    );
    assert_eq!(
        result["callerApproval"]["observedAllowance"],
        allowance.to_string()
    );
    (result, execution)
}

// A synthetic Jovian L1-info deposit. Its L1 and operator parameters match
// base_fee_oracle.cjs, not a claim about Base block 63180533's fee history.
fn base_deposit(hash: &Value, number: &str) -> Value {
    json!({
        "blockHash":hash, "blockNumber":number, "transactionIndex":"0x0",
        "hash":"0x723e3479f3f98e61665606e7504d5825af234b650f10548e26a9a0727af269d4",
        "sourceHash":"0x9c53a2c26ce018b188ff047117ee61b8d0763372b32fc0586e3b59fa819fe7bc",
        "from":"0xdeaddeaddeaddeaddeaddeaddeaddeaddead0001",
        "to":"0x4200000000000000000000000000000000000015",
        "gas":"0xf4240","type":"0x7e","value":"0x0",
        "input":concat!("0x3db6be2b000f424000000001000000000000000000000000000000010000000000000001",
            "00000000000000000000000000000000000000000000000000000000000003e8",
            "0000000000000000000000000000000000000000000000000000000000000001",
            "1111111111111111111111111111111111111111111111111111111111111111",
            "0000000000000000000000000000000000000000000000000000000000000000",
            "0000000100000000000000110001")
    })
}

fn sign_base_fixture(key: &secp256k1::SecretKey, build: &Value, nonce: u64, gas: u64) -> Vec<u8> {
    use alloy_primitives::keccak256;
    use alloy_rlp::Encodable;
    use secp256k1::{Message, Secp256k1};
    let envelope = |fields: &[u8]| {
        let mut out = vec![2];
        alloy_rlp::Header {
            list: true,
            payload_length: fields.len(),
        }
        .encode(&mut out);
        out.extend_from_slice(fields);
        out
    };
    let mut fields = Vec::new();
    for n in [8453, nonce, 5, 7, gas] {
        n.encode(&mut fields);
    }
    let bytes = |k: &str| hex::decode(&build["transaction"][k].as_str().unwrap()[2..]).unwrap();
    bytes("to").as_slice().encode(&mut fields);
    0u64.encode(&mut fields);
    bytes("data").as_slice().encode(&mut fields);
    fields.push(0xc0);
    let unsigned = envelope(&fields);
    if (nonce, gas) == (9, 600_000) {
        assert_eq!(
            build["opFees"]["estimate"]["unsignedTransaction"],
            format!("0x{}", hex::encode(&unsigned))
        );
    }
    let message = Message::from_digest(keccak256(unsigned).into());
    let (id, signature) = Secp256k1::new()
        .sign_ecdsa_recoverable(&message, key)
        .serialize_compact();
    u8::try_from(id.to_i32()).unwrap().encode(&mut fields);
    for n in signature.chunks_exact(32) {
        n[n.iter().position(|b| *b != 0).unwrap()..].encode(&mut fields);
    }
    envelope(&fields)
}

async fn verify_base_signed(
    api: &Api,
    req: &Value,
    q: &Value,
    funding: &Value,
    build: &Value,
    key: &secp256k1::SecretKey,
    forbidden: &std::sync::Mutex<Vec<String>>,
) -> Option<Value> {
    use alloy_primitives::keccak256;
    use sha2::{Digest, Sha256};
    use xone_execution_preparation::op_packed_cost::{
        data_cost, decode_packed_attributes, DataFeeRule,
    };
    let request = |wire: &[u8]| {
        let encoded = hex::encode(wire);
        forbidden.lock().unwrap().push(encoded.clone());
        json!({"fees":base_fee_request(),"bindingHash":build["bindingHash"],
            "transactionHash": format!("{:#x}",keccak256(wire)), "signedTransaction":format!("0x{encoded}")})
    };
    let wire = sign_base_fixture(key, build, 9, 600_000);
    let signed = request(&wire);
    let body = json!({"checkBaseSigned":signed});
    base_post_as(api, q, json!({}), 200, None, BASE_TENANT).await;
    base_post_as(
        api,
        q,
        body.clone(),
        403,
        Some("TENANT_POLICY_DENIED"),
        BASE_TENANT,
    )
    .await;
    base_post(
        api,
        q,
        json!({"checkBaseSigned":signed,"checkBaseFees":base_fee_request()}),
        400,
        Some("INVALID_BUILD_REQUEST"),
    )
    .await;
    let checked = base_post(api, q, body, 200, None).await;
    assert_eq!(checked["opFees"], build["opFees"]);
    assert_eq!(checked["transaction"], build["transaction"]);
    let proof = &checked["signedEnvelope"];
    assert_eq!(proof["transactionHash"], signed["transactionHash"]);
    assert_eq!(proof["signatureVerified"], true);
    assert_eq!(proof["templateMatched"], true);
    assert_eq!(proof["feeModel"], "JOVIAN");
    assert_eq!(proof["feeStatus"], "ESTIMATED");
    assert_eq!(proof["feeAuthority"], "FIXED_BLOCK_RPC");
    let deposit = base_deposit(&Value::Null, "0x1");
    let attrs = hex::decode(&deposit["input"].as_str().unwrap()[2..]).unwrap();
    let params = decode_packed_attributes(&attrs).unwrap();
    let l1 = data_cost(&params, DataFeeRule::Fjord, &wire, wire.len())
        .unwrap()
        .l1_data_fee_native
        .to_string()
        .parse::<u64>()
        .unwrap();
    let cost = &proof["fees"]["cost"];
    assert_eq!(proof["fees"]["depositHash"], deposit["hash"]);
    assert_eq!(
        cost["encoded_transaction_sha256"],
        hex::encode(Sha256::digest(&wire))
    );
    assert_eq!(
        cost["attributes_sha256"],
        hex::encode(Sha256::digest(&attrs))
    );
    assert_eq!(cost["l1_data_fee"], l1.to_string());
    assert_eq!(cost["operator_fee"], "50000017");
    assert_eq!(cost["gross_charge"], (l1 + 53_500_017).to_string());
    assert_eq!(cost["maximum_funding"], (l1 + 64_200_017).to_string());
    assert_eq!(cost["total_gas_refund"], "10700000");
    let funded = q["kind"] == "EXACT_OUT";
    assert_eq!(proof["fees"]["nativeBalanceCoversMaximum"], funded);
    assert_eq!(
        checked["blockers"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b == "CALLER_NATIVE_BALANCE_REQUIRED"),
        !funded
    );

    let mut bad_signature = wire.clone();
    *bad_signature.last_mut().unwrap() ^= 1;
    let mut bad_binding = signed.clone();
    bad_binding["bindingHash"] = json!("ab".repeat(32));
    let mut bad_hash = signed.clone();
    bad_hash["transactionHash"] = json!(format!("0x{}", "cd".repeat(32)));
    let before = signed_binding::saved(api);
    for mut changed in [
        bad_binding,
        bad_hash,
        request(&bad_signature),
        request(&sign_base_fixture(key, build, 10, 600_000)),
        request(&sign_base_fixture(key, build, 9, 600_001)),
    ] {
        changed["persistBinding"] = json!(true);
        base_post(
            api,
            q,
            json!({"checkBaseSigned":changed}),
            422,
            Some("BASE_V3_SPLIT_SIGNED_MISMATCH"),
        )
        .await;
    }
    assert!(signed_binding::saved(api) == before);
    let mut persist = signed.clone();
    persist["persistBinding"] = json!(true);
    let body = json!({"checkBaseSigned":persist});
    let registered = base_post(api, q, body.clone(), 200, None).await;
    let saved = signed_binding::registered(api, &before, &signed, &registered);
    let retry = base_post(api, q, body, 200, None).await;
    assert_eq!(retry["signedEnvelope"], registered["signedEnvelope"]);
    assert!(signed_binding::saved(api) == saved);
    signed_binding::check_frontend(
        api,
        (req, q, Some(funding)),
        build,
        &signed,
        &checked,
        &registered,
    )
    .await;
    println!("synthetic Base {}: signed L1 fee {l1}, gross {}, maximum {}, funded {funded}, 7 rejected builds", q["kind"], cost["gross_charge"], cost["maximum_funding"]);
    base_signed_vm::verify(q, &registered, &signed)
}

#[tokio::test]
#[ignore = "requires Base archive, XONE_BASE_SPLIT_EXECUTOR_JSON and XONE_BASE_FEE_ORACLE"]
async fn synthetic_base_signed_split() {
    synthetic_base_signed(false).await;
}

#[tokio::test]
#[ignore = "requires Base archive, XONE_BASE_SLIPSTREAM_EXECUTOR_JSON and XONE_BASE_FEE_ORACLE"]
async fn synthetic_base_signed_slipstream() {
    synthetic_base_signed(true).await;
}

async fn synthetic_base_signed(single: bool) {
    use ring::rand::{SecureRandom, SystemRandom};
    use secp256k1::{Secp256k1, SecretKey};
    let mut random = [0; 32];
    SystemRandom::new().fill(&mut random).unwrap();
    let key = SecretKey::from_slice(&random).unwrap();
    let public = key.public_key(&Secp256k1::new()).serialize_uncompressed();
    let caller = format!(
        "0x{}",
        hex::encode(&alloy_primitives::keccak256(&public[1..])[12..])
    );
    let variable = if single {
        "XONE_BASE_SLIPSTREAM_EXECUTOR_JSON"
    } else {
        "XONE_BASE_SPLIT_EXECUTOR_JSON"
    };
    let compiled: Value = serde_json::from_str(&std::env::var(variable).unwrap()).unwrap();
    let executor = serde_json::from_value(compiled["config"].clone()).unwrap();
    let oracle = FeeOracle::start(std::env::var_os("XONE_BASE_FEE_ORACLE").unwrap());
    // Only this local test substitutes the fee origin for an ephemeral account.
    let (_, [mut first, other], block) = base_archive(20, Some(12), None);
    let state = first.slipstream_context.as_mut().unwrap();
    let origin = state
        .origins
        .iter_mut()
        .find(|o| o.origin == state.view_origin)
        .unwrap();
    origin.origin.clone_from(&caller);
    state.view_origin.clone_from(&caller);
    let mut snapshot = baseline(BASE);
    snapshot.reference.block = serde_json::from_value(block).unwrap();
    let mut pools = vec![first.clone()];
    if !single {
        pools.push(other);
    }
    let api = configured_snapshot(snapshot, pools, 2, 20, Some(12), Some(&executor));
    for (reverse, sell, buy, cap) in BASE_SAMPLES {
        for exact_out in [false, true] {
            let journal = tempfile::NamedTempFile::new().unwrap().into_temp_path();
            let builder = signed_binding::builder(&api, &journal);
            let mut req = request(BASE, reverse);
            req["caller"] = json!(caller);
            if single {
                req["slippageBps"] = json!(50);
            }
            signed_binding::browser_constraints(&builder, &mut req);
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
            let q = if exact_out {
                req["buyAmount"] = json!(buy.to_string());
                req["maxSellAmount"] = json!(cap.to_string());
                builder
                    .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap()
            } else {
                let fields = req.as_object_mut().unwrap();
                fields.remove("buyAmount");
                fields.remove("maxSellAmount");
                req["kind"] = json!("EXACT_IN");
                req["sellAmount"] = json!(sell.to_string());
                builder
                    .quote(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap()
            };
            let build = base_post(&builder, &q, json!({}), 200, None).await;
            if single {
                assert_eq!(build["executionAdapterVersion"], "xone-base-slipstream/1");
                assert_eq!(q["routes"].as_array().unwrap().len(), 1);
                if exact_out {
                    assert_ne!(q["consumedIn"], build["binding"]["max_input"]);
                } else {
                    assert_ne!(q["grossBuyAmount"], build["binding"]["min_output"]);
                }
            }
            let (measured, execution) = base_rpc_build(
                &builder,
                &q,
                compiled["runtime"].as_str().unwrap(),
                &build,
                true,
                Some(oracle.clone()),
                Some((&key, &req)),
            )
            .await;
            drop(builder);
            base_receipt::verify(
                &api,
                &q,
                &compiled["runtime"],
                &measured,
                &key,
                &journal,
                execution.as_ref(),
            )
            .await;
        }
    }
}

fn base_binding(
    raw: &Value,
    pools: &[Pool; 2],
    executor: &xone_execution_plan::base_v3_split::Executor,
    exact_out: bool,
) -> Value {
    use xone_execution_plan::{
        base_v3_split::{bind_exact_in, bind_exact_out},
        exact_out, Plan,
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
        .try_into()
        .unwrap();
    let mut alias = executor.clone();
    alias.target = pools[0].pool_id.clone();
    let bound = if exact_out {
        let plan: exact_out::ExactOutPlan = serde_json::from_value(raw.clone()).unwrap();
        let call = bind_exact_out(&plan, pools, executor, now).unwrap();
        assert_eq!(call.allowance.amount, plan.max_sell_amount);
        assert!(bind_exact_out(&plan, pools, &alias, now).is_err());
        assert!(bind_exact_out(&plan, pools, executor, plan.context.deadline_ms).is_err());
        let mut wrong = plan.clone();
        wrong.max_sell_amount.0 += 1u8;
        assert!(bind_exact_out(&wrong, pools, executor, now).is_err());
        let mut context = plan.context.clone();
        context.caller = address(54);
        let wrong = exact_out::build(
            &context,
            &plan.allocation,
            &plan.snapshot,
            &plan.economic_policy_hash,
        )
        .unwrap();
        assert!(bind_exact_out(&wrong, pools, executor, now).is_err());
        call
    } else {
        let plan: Plan = serde_json::from_value(raw.clone()).unwrap();
        let call = bind_exact_in(&plan, pools, executor, now).unwrap();
        assert_eq!(call.allowance.amount, plan.allocation.sell_amount);
        assert!(bind_exact_in(&plan, pools, &alias, now).is_err());
        assert!(bind_exact_in(&plan, pools, executor, plan.context.deadline_ms).is_err());
        let mut wrong = plan.clone();
        wrong.allocation.routes.swap(0, 1);
        assert!(bind_exact_in(&wrong, pools, executor, now).is_err());
        // Recommit a conserving but incorrectly priced split.
        let mut allocation = plan.allocation.clone();
        allocation.routes[0].amount_out.0 += 1u8;
        allocation.routes[0].path.amount_out.0 += 1u8;
        allocation.routes[1].amount_out.0 -= 1u8;
        allocation.routes[1].path.amount_out.0 -= 1u8;
        let wrong = xone_execution_plan::build(
            &plan.context,
            &allocation,
            &plan.snapshot,
            &plan.economic_policy_hash,
        )
        .unwrap();
        assert!(bind_exact_in(&wrong, pools, executor, now).is_err());
        call
    };
    assert_eq!(bound.plan_hash, raw["plan_hash"]);
    assert_eq!(bound.allowance.spender, executor.target);
    assert_eq!(bound.transaction.data.len(), 2 + 2 * (4 + 32 * 9));
    json!(bound)
}

async fn verify_base_split(
    api: &Api,
    [first, other]: [&Pool; 2],
    block: &Value,
    target: u64,
    expected: u64,
    output: &str,
) {
    let mut req = request(BASE, false);
    req["caller"] = json!(first.slipstream_context.as_ref().unwrap().view_origin);
    req["sellToken"] = json!(first.token0);
    req["buyToken"] = json!(first.token1);
    req["buyAmount"] = json!(target.to_string());
    req["maxSellAmount"] = json!("2000000000000000000");
    let price = |pool, amount| concentrated_input(pool, false, amount);
    // All allocations stay inside the first initialized tick interval.
    let grid = (0..=8)
        .map(|k| {
            let amount = target * k / 8;
            price(first, amount) + price(other, target - amount)
        })
        .min()
        .unwrap();
    assert_eq!(grid, expected);
    assert!(grid < price(first, target).min(price(other, target)));
    let quote = api
        .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
        .await
        .unwrap();
    assert_eq!(&quote["snapshotRef"]["block"], block);
    check_combination_options(api, &quote).await;
    let routes = quote["routes"].as_array().unwrap();
    assert_eq!(routes.len(), 2);
    let (mut total, mut paid) = (0, 0);
    for pool in [first, other] {
        let route = routes
            .iter()
            .find(|r| r["edges"][0]["pool_id"] == pool.pool_id)
            .unwrap();
        let out = route["amount_out"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let input = price(pool, out);
        assert_eq!(route["amount_in"], input.to_string());
        assert_eq!(
            quote["quality"]["pathPolicy"][pool.protocol.as_str()],
            SLIP_ORDERED
        );
        paid += input;
        total += out;
    }
    assert_eq!(total, target);
    assert!(paid <= grid);
    assert_eq!(quote["requiredSellAmount"], paid.to_string());
    println!("Base 63180533: {paid} WETH atoms for {target} USDC atoms");
    if let Some(path) = std::env::var_os(output) {
        write_archive(path, &quote_evidence(api, req, quote).await);
    }
}

fn find<'a>(rows: &'a Value, key: &str, value: &str) -> &'a Value {
    rows.as_array()
        .unwrap()
        .iter()
        .find(|row| row[key] == value)
        .unwrap_or_else(|| panic!("missing {key}={value}"))
}

// The model describes potential combinations. The current pool must also be
// eligible, and the selected route must use the same protocol view.
async fn check_combination_options(api: &Api, quote: &Value) {
    let options = get_json(api, "/v1/quote-options").await;
    let key = quote["chainKey"].as_str().unwrap();
    let chain = find(&options["chains"], "chainKey", key);
    assert_eq!(chain["snapshotRef"], quote["snapshotRef"]);
    let edges: Vec<_> = quote["routes"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|route| route["edges"].as_array().unwrap())
        .collect();
    assert!(edges.len() >= 2);
    for edge in &edges {
        let profile = edge["protocol"].as_str().unwrap();
        let catalog = &options["protocolCatalog"][profile];
        assert_eq!(catalog["modelVersion"], "xone-protocol-capabilities/43");
        let rule = find(&catalog["exactOutCombinations"], "chainKey", key);
        assert_eq!(rule["verification"], "FAST");
        assert_eq!(rule["quoteOnly"], true);
        assert_eq!(rule["requiresCaller"], true);
        assert_eq!(rule["requiresRecipient"], true);
        assert_eq!(rule["orderedSplits"], true);
        assert_eq!(rule["maxHops"], 8);
        let peers = rule["protocols"].as_array().unwrap();
        assert!(edges.iter().all(|peer| peers.contains(&peer["protocol"])));
        let pool = find(&chain["pools"], "poolId", edge["pool_id"].as_str().unwrap());
        let view = find(&chain["protocolViews"], "protocol", profile);
        assert_eq!(pool["capabilities"], view["capabilities"]);
        assert_eq!(pool["capabilities"]["exactOutCombinations"], json!([rule]));
        assert_eq!(pool["execution"]["preparation"], false);
        assert_eq!(pool["execution"]["walletSubmission"], false);
        let binding = format!("{profile}@{}", pool["adapterVersion"].as_str().unwrap());
        assert_eq!(quote["protocolViewIds"][binding], view["viewId"]);
        assert_eq!(pool["protocolViewId"], view["viewId"]);
        let eligibility = &pool["exactOutCombinationEligibility"];
        assert_eq!(eligibility["scope"], "POOL_ONLY");
        assert_eq!(eligibility["multiHop"], true, "{profile}: {eligibility}");
        assert_eq!(
            eligibility["orderedSplit"], true,
            "{profile}: {eligibility}"
        );
        assert!(eligibility["reason"].is_null());
    }
}

#[tokio::test]
async fn combination_options_separate_model_from_pool_state_and_limits() {
    for key in CHAINS {
        let [mut pair, good] = pools(key);
        let reason = if let Some(v2) = pair.v2.as_mut() {
            v2.swap = None;
            "MISSING_V2_SWAP_STATE"
        } else {
            let state = pair.stable.as_mut().unwrap();
            state.raw_balance0 = None;
            state.raw_balance1 = None;
            "MISSING_RAW_BALANCES"
        };
        let mut wrong = good.clone();
        wrong.pool_id = address(99);
        wrong.token0 = address(11);
        // A different deployment can share the adapter view, but two pools
        // cannot attest different bytecode for one factory in a snapshot.
        let other = wrong.v3.as_mut().unwrap();
        other.factory = address(98);
        other.factory_code_sha256 = "e".repeat(64);
        let api = configured(vec![pair, wrong, good], 1, 4);
        let options = get_json(&api, "/v1/quote-options").await;
        let live = &find(&options["chains"], "chainKey", key)["pools"];
        let valid = find(live, "poolId", &address(102));
        let invalid = find(live, "poolId", &address(99));
        assert_eq!(valid["protocolViewId"], invalid["protocolViewId"]);
        assert_eq!(valid["capabilities"], invalid["capabilities"]);
        assert_eq!(valid["exactOutCombinationEligibility"]["multiHop"], true);
        assert_eq!(
            valid["exactOutCombinationEligibility"]["orderedSplit"],
            false
        );
        for (pool, why) in [
            (find(live, "poolId", &address(101)), reason),
            (invalid, "DEPLOYMENT_OR_STATE_MISMATCH"),
        ] {
            let scope = &pool["exactOutCombinationEligibility"];
            assert_eq!(scope["multiHop"], false);
            assert_eq!(scope["orderedSplit"], false);
            assert_eq!(scope["reason"], why);
            assert_eq!(pool["available"], true);
        }
    }
}

#[tokio::test]
async fn combination_options_respect_one_pool_per_hop_without_disabling_multihop() {
    for max_hops in [1, 2] {
        let (mut cfg, snapshot) = snapshot_inputs(baseline(BASE), pools(BASE).into(), 2, 4, None, None);
        let routing = &mut cfg.config.routing;
        routing.max_hops = max_hops;
        routing.max_pools_per_hop = Some(1);
        assert!(routing.max_splits >= 2 && routing.max_candidates >= 2);
        let api = Api::new(fixture_policy::bind(cfg)).unwrap();
        api.replica.install_baseline(snapshot).unwrap();
        let options = get_json(&api, "/v1/quote-options").await;
        let chain = find(&options["chains"], "chainKey", BASE);
        assert_eq!(chain["poolCount"], 2);
        for pool in chain["pools"].as_array().unwrap() {
            let scope = &pool["exactOutCombinationEligibility"];
            assert_eq!(scope["multiHop"], max_hops == 2);
            assert_eq!(scope["orderedSplit"], false);
            assert_eq!(
                scope["reason"],
                json!((max_hops == 1).then_some("ROUTING_LIMITS"))
            );
        }
    }
}

#[tokio::test]
async fn chain_summary_is_authorized_and_tracks_ready_missing_and_revoked_views() {
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;
    let api = api(pools(BASE).into());
    let unauthorized = api
        .handler()
        .oneshot(Request::get("/v1/chains").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    for ready in [true, false] {
        if !ready {
            api.replica.suspend(BASE);
        }
        let summary = get_json(&api, "/v1/chains").await;
        let options = get_json(&api, "/v1/quote-options").await;
        let missing = find(&summary["chains"], "chainKey", "solana:localnet");
        assert_eq!(missing["ready"], false);
        assert_eq!(missing["protocolViews"], json!([]));
        assert_eq!(missing["poolCount"], 0);
        for field in ["head", "snapshotRef", "graphVersion", "viewId"] {
            assert_eq!(missing.get(field), Some(&Value::Null));
        }
        let chain = find(&summary["chains"], "chainKey", BASE);
        let source = find(&options["chains"], "chainKey", BASE);
        assert_eq!(chain["ready"], ready);
        assert_eq!(chain["head"], source["snapshotRef"]["block"]);
        assert_eq!(chain["headScope"], "LOCAL_QUOTE_VIEW");
        assert_eq!(chain["configuredConfirmationTag"], "latest");
        assert_eq!(chain["finality"], "UNKNOWN");
        assert!(chain.get("pools").is_none());
        for field in [
            "ready",
            "snapshotRef",
            "graphVersion",
            "viewId",
            "poolCount",
            "ownerService",
        ] {
            assert_eq!(chain[field], source[field], "{field}");
        }
        assert_eq!(chain["protocolViews"].as_array().unwrap().len(), 2);
        for view in chain["protocolViews"].as_array().unwrap() {
            let full = find(
                &source["protocolViews"],
                "viewId",
                view["viewId"].as_str().unwrap(),
            );
            assert_eq!(view["ready"], ready);
            for field in [
                "protocol",
                "adapterVersion",
                "parentViewId",
                "valid",
                "ready",
                "capabilities",
            ] {
                assert_eq!(view[field], full[field], "{field}");
            }
        }
        if !ready {
            for pool in source["pools"].as_array().unwrap() {
                let scope = &pool["exactOutCombinationEligibility"];
                assert_eq!(scope["reason"], "CHAIN_NOT_READY");
                assert_eq!(scope["multiHop"], false);
                assert_eq!(scope["orderedSplit"], false);
            }
        }
    }
}

async fn quote_evidence(api: &Api, req: Value, quote: Value) -> Value {
    let id = quote["quoteId"].as_str().unwrap();
    let evidence = get_json(api, &format!("/internal/quotes/{id}/evidence")).await;
    assert_eq!(evidence["quote"], quote);
    assert_eq!(evidence["expired"], false);
    assert_eq!(evidence["snapshot_valid"], true);
    assert_eq!(evidence["price_current"], true);
    assert!(evidence["execution_plan"].is_object());
    json!({"request":req,"response":quote,"plan":evidence["execution_plan"]})
}

fn write_archive(path: std::ffi::OsString, value: &Value) {
    let file = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(path)
        .unwrap();
    serde_json::to_writer(file, value).unwrap();
}

async fn export_options(api: &Api, sample: &str) {
    let options = get_json(api, "/v1/quote-options").await;
    let mut details = Vec::new();
    for chain in options["chains"].as_array().unwrap() {
        for pool in chain["pools"].as_array().unwrap() {
            let key = chain["chainKey"].as_str().unwrap();
            let id = pool["poolId"].as_str().unwrap();
            let view = chain["viewId"].as_str().unwrap();
            let protocol = pool["protocolViewId"].as_str().unwrap();
            let path =
                format!("/v1/pools/{id}?chainKey={key}&viewId={view}&protocolViewId={protocol}");
            let detail = get_json(api, &path).await;
            for field in ["chainKey", "viewId", "graphVersion", "snapshotRef"] {
                assert_eq!(detail[field], chain[field]);
            }
            for field in ["poolId", "protocolViewId", "available", "unavailableReason"] {
                assert_eq!(detail[field], pool[field]);
            }
            let committed = api.replica.view(key).unwrap();
            let source = committed.pools.iter().find(|p| p.pool_id == id).unwrap();
            assert_eq!(detail["pool"], json!(source));
            assert_eq!(detail["stateHash"], hash(source).unwrap());
            details.push(detail);
        }
    }
    assert_eq!(details.len(), 2, "{sample}");
    if let Some(dir) = std::env::var_os("XONE_POOL_OUTPUT") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_archive(
            dir.join(format!("{sample}.json")).into_os_string(),
            &json!(details),
        );
    }
    if let Some(dir) = std::env::var_os("XONE_OPTIONS_OUTPUT") {
        let dir = std::path::PathBuf::from(dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_archive(
            dir.join(format!("{sample}.json")).into_os_string(),
            &options,
        );
    }
}

const AVAX: &str = "evm:43114";
const AVAX_V3_HASH: &str = "8e2e7189ed878d23159e2f650684b91220a4a69e433c59cf298653302b813b1b";
const LFJ_FACTORY: &str = "0x8e42f2f4101563bf679975178e880fd87d3efd4e";
const LFJ_SINGLE: &str = "AVALANCHE_LFJ_SINGLE_ROUTE_EXPLICIT_SURPLUS_EXTERNAL_FUNDING";
const LFJ_SPLIT: &str = "AVALANCHE_LFJ_ORDERED_ROUTES_EXPLICIT_SURPLUS_EXTERNAL_FUNDING";

fn avalanche_v3() -> Pool {
    let [_, mut pool] = pools(BASE);
    pool.chain_key = AVAX.into();
    let core = pool.v3.as_mut().unwrap();
    core.factory = "0x740b1c1de25031c31ff4fc9a62f554a55cdc1bad".into();
    core.factory_code_sha256 = AVAX_V3_HASH.into();
    pool
}

// Preserve the contract vector's bins and fees under synthetic Avalanche identities.
fn avalanche_lfj(case: &Value, x: usize, y: usize) -> Pool {
    let mut pool: Pool = serde_json::from_value(case["pool"].clone()).unwrap();
    pool.chain_key = AVAX.into();
    pool.token0 = address(x);
    pool.token1 = address(y);
    let p = &mut *pool;
    let state = p.lfj.as_mut().unwrap();
    state.factory = LFJ_FACTORY.into();
    state.factory_code_sha256 =
        "229e8c0acf88aedd83d54f83ab3f88600a103dc82f00f4b7e6a4989379a023b6".into();
    state.implementation = "0xee5a90098b270596ec35d637b30d908c862c86df".into();
    state.implementation_code_sha256 =
        "4aee3bec3110018e4fcfb94dff0855577520c1a4d18a03ac5aeade434368d55c".into();
    state.code_sha256 =
        xone_domain::lfj::clone_sha256(&state.implementation, &p.token0, &p.token1, state.bin_step)
            .unwrap();
    pool
}

fn lfj_vectors() -> Value {
    serde_json::from_str(include_str!("../../../test/contracts/lfj-exact-out.json")).unwrap()
}

#[tokio::test]
async fn avalanche_lfj_surplus_is_bound_to_the_correct_hop_in_both_directions() {
    let corpus = lfj_vectors();
    // One direction needs exactly 10,000 intermediate atoms. The opposite
    // direction asks for 10,000 final atoms. LFJ delivers 10,001 in either case.
    assert_eq!(v3_input(9969), 10000);
    for reverse in [false, true] {
        let vector = &corpus["cases"][if reverse { 49usize } else { 193usize }];
        assert_eq!(vector["zero_for_one"], !reverse);
        assert_eq!(vector["target_output"], "10000");
        assert_eq!(vector["output_surplus"], "1");
        let sold = vector["required_input"]
            .as_str()
            .unwrap()
            .parse::<u64>()
            .unwrap();
        let path = api(vec![avalanche_lfj(vector, 10, 20), avalanche_v3()]);
        let mut req = request(AVAX, reverse);
        req["buyAmount"] = json!(if reverse { "10000" } else { "9969" });
        let input = if reverse { v3_input(sold) } else { sold };
        req["maxSellAmount"] = json!(input.to_string());
        let q = path
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        check_combination_options(&path, &q).await;
        assert_eq!(q["requiredSellAmount"], input.to_string());
        let r = &q["routes"][0];
        assert_eq!(r["factory"], "");
        let bin_edge = &r["edges"][usize::from(reverse)];
        assert_eq!(bin_edge["protocol"], xone_domain::lfj::PROFILE);
        assert_eq!(bin_edge["zero_for_one"], vector["zero_for_one"]);
        for profile in ["lfj-lb-v21", "uniswap-v3"] {
            assert_eq!(q["quality"]["pathPolicy"][profile], LFJ_SINGLE);
        }
        if reverse {
            assert_eq!(
                r["amounts"],
                json!([
                    input.to_string(),
                    vector["required_input"],
                    vector["actual_output"]
                ])
            );
            assert!(r.get("intermediate_surplus").is_none());
            assert_eq!(r["target_output"], req["buyAmount"]);
            assert_eq!(q["outputSurplus"], "1");
        } else {
            assert_eq!(
                r["amounts"],
                json!([vector["required_input"], "10000", "9969"])
            );
            assert_eq!(r["intermediate_surplus"], json!({(address(20)):"1"}));
            assert_eq!(q["outputSurplus"], "0");
        }
        check_plan(&req, &q, LFJ_FACTORY);
        req["maxSellAmount"] = json!((input - 1).to_string());
        assert!(path
            .quote_exact_out(serde_json::from_value(req).unwrap())
            .await
            .is_err());
    }
}

#[tokio::test]
async fn avalanche_lfj_rejects_unbound_code_and_cross_hop_aliases() {
    let corpus = lfj_vectors();
    for change in 0..4 {
        let mut lfj = avalanche_lfj(&corpus["cases"][193], 10, 20);
        let mut v3 = avalanche_v3();
        let mut req = request(AVAX, false);
        let state = lfj.lfj.as_mut().unwrap();
        match change {
            0 => state.code_sha256 = "f".repeat(64),
            1 => state.implementation_code_sha256 = "f".repeat(64),
            2 => v3.v3.as_mut().unwrap().factory_code_sha256 = "f".repeat(64),
            _ => req["recipient"] = json!(state.implementation),
        }
        assert!(
            api(vec![lfj, v3])
                .quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .is_err(),
            "change {change}"
        );
    }
}

async fn avalanche_build(api: &Api, q: &Value, req: &Value) -> Value {
    let unsupported = Some("EXECUTION_ADAPTER_UNSUPPORTED");
    let exact_in = q["kind"] == "EXACT_IN";
    for body in [
        json!({"checkLfjFunding":true}),
        json!({"checkLfjSimulation":true}),
        json!({"checkLfjLatest":base_fee_request()}),
    ] {
        let mut offline = api.clone();
        std::sync::Arc::make_mut(&mut offline.config).config.chains[0]
            .rpc_urls
            .clear();
        post_build_as(
            &offline,
            q,
            &body,
            422,
            Some("PREPARATION_RPC_NOT_CONFIGURED"),
            &api.config.token,
        )
        .await;
    }
    post_build_as(
        api,
        q,
        &json!({"checkBaseFunding":true}),
        422,
        unsupported,
        &api.config.token,
    )
    .await;
    for missing in [true, false] {
        let mut disabled = api.clone();
        let config = &mut std::sync::Arc::make_mut(&mut disabled.config).config;
        if missing {
            let executor = config.api.lfj_v3_execution.remove(AVAX).unwrap();
            config
                .api
                .lfj_single_execution
                .insert(AVAX.into(), executor);
            post_build_as(
                &disabled,
                q,
                &json!({"checkLfjSimulation":true}),
                422,
                unsupported,
                &api.config.token,
            )
            .await;
        } else {
            config.simulation.allowed_targets.clear();
        }
        post_build_as(
            &disabled,
            q,
            &json!({}),
            422,
            if missing && exact_in {
                Some("INDEPENDENT_SIMULATION_UNAVAILABLE")
            } else {
                unsupported
            },
            &api.config.token,
        )
        .await;
    }
    let result = post_build_as(api, q, &json!({}), 200, None, &api.config.token).await;
    let binding = &result["binding"];
    assert_eq!(result["executionAdapterVersion"], "xone-lfj-v3/1");
    assert_eq!(result["deploymentVerified"], false);
    assert_eq!(result["transaction"], binding["transaction"]);
    assert_eq!(result["bindingHash"], binding["binding_hash"]);
    assert_eq!(result["routeSettlementHash"], q["routeSettlementHash"]);
    assert_eq!(binding["max_input"], q["consumedIn"]);
    assert_eq!(binding["min_output"], q["minBuyAmount"]);
    let settlement = &q["routeSettlements"][0];
    if exact_in {
        assert_eq!(binding["max_input"], req["sellAmount"]);
        assert_eq!(binding["mid_input"], settlement["amounts"][1]);
        assert_eq!(binding["mid_delivered"], settlement["amounts"][1]);
        assert_eq!(binding["intermediate_surplus"], "0");
        assert_eq!(result["intermediateSurplus"], json!({}));
        assert_eq!(result["outputSurplus"], "0");
    } else {
        let hops = &settlement["hops"];
        assert_eq!(binding["max_input"], q["requiredSellAmount"]);
        assert_eq!(binding["mid_input"], hops[1]["amountIn"]);
        assert_eq!(binding["mid_delivered"], hops[0]["amountDelivered"]);
        assert_eq!(
            binding["intermediate_surplus"],
            hops[0]["intermediateSurplus"]
        );
        assert_eq!(result["intermediateSurplus"], q["intermediateSurplus"]);
        assert_eq!(result["outputSurplus"], q["outputSurplus"]);
    }
    assert_eq!(binding["expected_output"], q["grossBuyAmount"]);
    assert_eq!(result["callerApproval"]["requiredInput"], q["consumedIn"]);
    assert_eq!(result["callerApproval"]["status"], "UNKNOWN");
    assert_eq!(result["intermediateSurplusRecipient"], req["caller"]);
    assert_eq!(result["recipient"], req["recipient"]);
    result
}

#[tokio::test]
#[ignore = "requires XONE_AVALANCHE_WINDOW from block 32617510"]
async fn archived_avalanche_lfj_v3_multihop() {
    let report: Value = serde_json::from_slice(
        &std::fs::read(std::env::var_os("XONE_AVALANCHE_WINDOW").unwrap()).unwrap(),
    )
    .unwrap();
    let last = report["successors"].as_array().unwrap().last().unwrap();
    let mut snapshot = baseline(AVAX);
    snapshot.reference = serde_json::from_value(last["reference"].clone()).unwrap();
    assert_eq!(snapshot.reference.block.number_or_slot, 32617510);
    let [mut v3, lfj]: [Pool; 2] = serde_json::from_value(last["pools"].clone()).unwrap();
    assert_eq!(v3.token1, lfj.token1);
    // The historical report includes factory registration but no factory
    // bytecode. Supplement the digest from the Go deployment configuration.
    let core = v3.v3.as_mut().unwrap();
    assert!(core.factory_code_sha256.is_empty() || core.factory_code_sha256 == AVAX_V3_HASH);
    core.factory_code_sha256 = AVAX_V3_HASH.into();
    let (mut cfg, snapshot) = snapshot_inputs(snapshot, vec![lfj.clone(), v3.clone()], 2, 4, None, None);
    let executor = std::env::var_os("XONE_LFJ_V3_EXECUTOR_JSON");
    if let Some(raw) = &executor {
        let target: xone_config::LfjSingleExecutor =
            serde_json::from_str(raw.to_str().unwrap()).unwrap();
        let config = &mut cfg.config;
        config
            .simulation
            .allowed_targets
            .push(target.target.clone());
        config.api.lfj_v3_execution.insert(AVAX.into(), target);
    }
    let api = Api::new(fixture_policy::bind(cfg)).unwrap();
    api.replica.install_baseline(snapshot).unwrap();
    let mut rows = vec![];
    let mut orders = vec![(&lfj, &v3, "1000000", false), (&v3, &lfj, "1000", false)];
    if std::env::var_os("XONE_LFJ_V3_BOTH").is_some_and(|v| v == "1") {
        assert!(
            executor.is_some(),
            "both modes require XONE_LFJ_V3_EXECUTOR_JSON"
        );
        orders.extend([(&lfj, &v3, "3315", true), (&v3, &lfj, "303375", true)]);
    }
    for (first, last_pool, amount, exact_in) in orders {
        let mut req = request(AVAX, false);
        req["sellToken"] = json!(first.token0);
        req["buyToken"] = json!(last_pool.token0);
        let q = if exact_in {
            let fields = req.as_object_mut().unwrap();
            fields.remove("buyAmount");
            fields.remove("maxSellAmount");
            req["kind"] = json!("EXACT_IN");
            req["sellAmount"] = json!(amount);
            req["slippageBps"] = json!(50);
            api.quote(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap()
        } else {
            req["buyAmount"] = json!(amount);
            req["maxSellAmount"] = json!("1000000000");
            api.quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                .await
                .unwrap()
        };
        assert_eq!(q["snapshotRef"]["block"], last["reference"]["block"]);
        let path = if exact_in {
            &q["routes"][0]["path"]
        } else {
            check_combination_options(&api, &q).await;
            assert_eq!(q["quality"]["pathPolicy"]["lfj-lb-v21"], LFJ_SINGLE);
            &q["routes"][0]
        };
        assert_eq!(path["edges"][0]["pool_id"], first.pool_id);
        assert_eq!(path["edges"][1]["pool_id"], last_pool.pool_id);
        let mut row = quote_evidence(&api, req, q).await;
        if executor.is_some() {
            row["build"] = avalanche_build(&api, &row["response"], &row["request"]).await;
        }
        rows.push(row);
    }
    if let Ok(runtime) = std::env::var("XONE_LFJ_V3_RUNTIME") {
        lfj_v3_rpc::verify(&api, &mut rows, &runtime).await;
    }
    if let Some(path) = std::env::var_os("XONE_AVALANCHE_OUTPUT") {
        write_archive(path, &Value::Array(rows));
    }
    export_options(&api, "avalanche").await;
}

#[tokio::test]
async fn bsc_lm_paths_match_integer_deltas_with_both_pancake_peers() {
    let lm = bsc_lm();
    let [mut pair, cl] = pools("evm:56");
    pair.token0 = address(20);
    pair.token1 = address(30);
    align_pair(&mut pair, &lm);
    check_context_path(lm.clone(), pair).await;
    check_context_path(lm, cl).await;
}

#[tokio::test]
async fn bsc_lm_paths_reject_unbound_deployments_and_role_aliases() {
    let [_, cl] = pools("evm:56");
    for change in 0..4 {
        let mut peer = cl.clone();
        let mut lm = bsc_lm();
        let mut req = request("evm:56", false);
        let state = lm.pancake_bsc_lm.as_mut().unwrap();
        match change {
            0 => state.ledger.master_chef.code_sha256 = "f".repeat(64),
            1 => {
                let digest = "f".repeat(64);
                peer.v3.as_mut().unwrap().factory_code_sha256 = digest.clone();
                state.ledger.core.factory_code_sha256 = digest;
            }
            2 => req["caller"] = json!(state.ledger.lm.address),
            _ => req["recipient"] = json!(state.predecessors[0].address),
        }
        assert!(
            api(vec![lm, peer])
                .quote_exact_out(serde_json::from_value(req).unwrap())
                .await
                .is_err(),
            "change {change}"
        );
    }
}

#[tokio::test]
#[ignore = "requires XONE_GRID_REPORTS with the archived BSC LM parser baseline"]
async fn archived_bsc_lm_with_synthetic_pair() {
    let path = std::path::PathBuf::from(std::env::var_os("XONE_GRID_REPORTS").unwrap())
        .join("bsc-pancake-v3/report.json");
    let report: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let lm: Pool =
        serde_json::from_value(report["parser_baseline"]["body"]["pools"][0].clone()).unwrap();
    assert_eq!(
        lm.pancake_bsc_lm.as_ref().unwrap().ledger.block_number,
        136166651
    );
    // Only LM is archived. This is not a same-block mainnet pair capture.
    let [mut pair, _] = pools("evm:56");
    pair.token0.clone_from(&lm.token1);
    pair.token1 = "0xeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeeee1".into();
    align_pair(&mut pair, &lm);
    let api = check_context_path(lm, pair).await;
    export_options(&api, "bsc-lm-synthetic-pair").await;
}

#[tokio::test]
async fn mixed_pair_v3_matches_both_hop_orders_and_competes_with_direct() {
    for chain in CHAINS {
        let [pair, cl] = pools(chain);
        let path = api(vec![pair.clone(), cl.clone()]);
        let mut direct = cl.clone();
        direct.pool_id = address(103);
        direct.token0 = pair.token0.clone();
        let competing = configured(vec![pair.clone(), cl.clone(), direct], 1, 4);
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
            if !reverse {
                check_combination_options(&path, &quote).await;
            }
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Shared {
    Neither,
    Pair,
    Concentrated,
}

fn set_balances(pool: &mut Pool, x: u64, y: u64, extra: u64) {
    pool.reserve0 = Amount(x.into());
    pool.reserve1 = Amount(y.into());
    let balance0 = Amount((x + extra).into());
    let balance1 = pool.reserve1.clone();
    if let Some(v2) = pool.v2.as_mut() {
        let swap = v2.swap.as_mut().unwrap();
        swap.raw_balance0 = balance0;
        swap.raw_balance1 = balance1;
    } else {
        let stable = pool.stable.as_mut().unwrap();
        stable.raw_balance0 = Some(balance0);
        stable.raw_balance1 = Some(balance1);
    }
}

// B-C has a shallow, better-priced pair and a deep V3 market. A-B is
// optionally shared by both paths and sees the first leg's updated balances.
fn split_pools(chain: &str, shared: Shared, reverse: bool) -> Vec<Pool> {
    let [mut pair, cl] = pools(chain);
    let mut common = if shared == Shared::Pair {
        let mut common = pair.clone();
        set_balances(&mut common, 256, 256, 5);
        common
    } else {
        cl.clone()
    };
    common.pool_id = address(103);
    common.token0 = address(10);
    common.token1 = address(20);
    pair.token0 = address(20);
    pair.token1 = address(30);
    let (x, y) = if reverse { (60, 30) } else { (30, 60) };
    set_balances(&mut pair, x, y, 0);
    let mut result = vec![pair, cl];
    if shared != Shared::Neither {
        result.push(common);
    }
    result
}

// Independent integer replay in the input/output orientation. Pancake
// quotes from the reserves but the next trade sees all observed balances.
fn trade_pair(
    bsc: bool,
    reserves: &mut [u64; 2],
    balances: &mut [u64; 2],
    out: u64,
) -> Option<u64> {
    let [x, y] = *reserves;
    if out >= y || out >= balances[1] {
        return None;
    }
    let fee = |input: u64| if bsc { 0 } else { input * 30 / 10000 };
    let after_out = balances[1] - out - fee(balances[1] - y);
    let after_in = |gross: u64| balances[0] + gross - fee(balances[0] + gross - x);
    let gross = if bsc {
        x * out * 10_000 / ((y - out) * 9975) + 1
    } else {
        (1..=10_000u64).find(|&gross| after_in(gross) * after_out >= x * y)?
    };
    *balances = [after_in(gross), after_out];
    *reserves = *balances;
    Some(gross)
}

fn replay(
    bsc: bool,
    shared: Shared,
    reverse: bool,
    legs: &[(bool, u64)],
) -> Option<(u64, Vec<Vec<String>>)> {
    let mut common = [256, 256];
    let mut observed = if reverse { [256, 261] } else { [261, 256] };
    let mut total = 0;
    let mut amounts = Vec::new();
    for &(pair_branch, target) in legs {
        let mut leg = vec![target];
        let mut output = target;
        for is_common in [reverse, !reverse] {
            if is_common {
                output = match shared {
                    Shared::Neither => continue,
                    Shared::Pair => trade_pair(bsc, &mut common, &mut observed, output)?,
                    // With L=3e9, both same-direction trades together move
                    // price by <1e-6. Each costs out+1 before the rounded fee.
                    Shared::Concentrated => v3_input(output),
                };
            } else if pair_branch {
                output = trade_pair(bsc, &mut [30, 60], &mut [30, 60], output)?;
            } else {
                output = v3_input(output);
            }
            leg.push(output);
        }
        total += output;
        amounts.push(leg.iter().rev().map(u64::to_string).collect());
    }
    Some((total, amounts))
}

#[tokio::test]
async fn mixed_splits_reprice_the_second_shared_v3_swap_at_the_first_swaps_q96_price() {
    use num_bigint::BigUint;
    use num_traits::ToPrimitive;

    // Exact token1 output moves sqrt(P) down by ceil(out * Q96 / L).
    // Integrate token0 input over that interval and round the 3000 ppm fee up.
    let q96 = BigUint::from(1u8) << 96usize;
    let liquidity = 3_000_000_000u64;
    let swap = |price: &BigUint, out: u64| {
        let delta = (&q96 * out + (liquidity - 1)) / liquidity;
        let next = price - &delta;
        // Still above the next initialized tick at -120.
        assert!(&next * 1000u64 > &q96 * 995u64);
        let denominator = price * &next;
        let net = ((&q96 * liquidity * delta + &denominator - 1u8) / denominator)
            .to_u64()
            .unwrap();
        ((net * 1_000_000).div_ceil(997_000), next)
    };
    for chain in CHAINS.into_iter().chain([AVAX]) {
        let markets = if chain == AVAX {
            // A single unit-price LFJ bin is cheaper than the parallel V3
            // route but cannot fill the order alone. Both share the prefix.
            let mut lfj = avalanche_lfj(&lfj_vectors()["cases"][96], 20, 30);
            let state = lfj.lfj.as_mut().unwrap();
            state.bins.retain(|bin| bin.id == 1 << 23);
            state.raw_reserve0.0 = &state.protocol_fees0.0 + &state.bins[0].reserve0.0;
            state.raw_reserve1.0 = &state.protocol_fees1.0 + &state.bins[0].reserve1.0;
            let mut shared = avalanche_v3();
            shared.pool_id = address(103);
            shared.token0 = address(10);
            shared.token1 = address(20);
            vec![lfj, avalanche_v3(), shared]
        } else {
            let mut markets = split_pools(chain, Shared::Concentrated, false);
            set_balances(&mut markets[0], 3_000_000, 6_000_000, 0);
            markets
        };
        let api = configured(markets, 2, 40);
        let mut req = request(chain, false);
        req["buyAmount"] = json!("4000000");
        req["maxSellAmount"] = json!("10000000");
        let quote = api
            .quote_exact_out(serde_json::from_value(req).unwrap())
            .await
            .unwrap();
        let routes = quote["routes"].as_array().unwrap();
        assert_eq!(routes.len(), 2);
        if chain == AVAX {
            for profile in ["lfj-lb-v21", "uniswap-v3"] {
                assert_eq!(quote["quality"]["pathPolicy"][profile], LFJ_SPLIT);
            }
            let branch = routes
                .iter()
                .find(|r| r["edges"][1]["protocol"] == "lfj-lb-v21")
                .unwrap();
            let out = branch["amount_out"]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap();
            assert!((1..=1_008_642).contains(&out));
            // base factor 20, step 20, no variable fee -> 4 ppm.
            assert_eq!(
                branch["amounts"][1],
                (out * 1_000_000).div_ceil(999996).to_string()
            );
        }
        let mut price = q96.clone();
        let mut total = 0;
        for (index, route) in routes.iter().enumerate() {
            assert_eq!(route["edges"][0]["pool_id"], address(103));
            let mid = route["amounts"][1]
                .as_str()
                .unwrap()
                .parse::<u64>()
                .unwrap();
            let (gross, next) = swap(&price, mid);
            if index == 1 {
                assert!(gross > swap(&q96, mid).0);
            }
            assert_eq!(route["amounts"][0], gross.to_string());
            price = next;
            total += gross;
        }
        assert_eq!(quote["requiredSellAmount"], total.to_string());
    }
}

#[tokio::test]
async fn mixed_splits_match_atomic_oracle_for_each_order_and_shared_market() {
    for chain in CHAINS {
        let mut cases = vec![
            (Shared::Neither, false),
            (Shared::Pair, false),
            (Shared::Concentrated, false),
        ];
        if matches!(chain, "evm:56" | BASE) {
            // At this size 100, 500 and 3000 ppm round to one fee unit.
            // Both contextual variants have higher liquidity, so the
            // same out+2 replay applies to both visits to the shared pool.
            cases.push((Shared::Concentrated, true));
        }
        for (shared, contextual) in cases {
            for reverse in [false, true] {
                let bsc = chain == "evm:56";
                let mut best = u64::MAX;
                let mut single = u64::MAX;
                for first in [false, true] {
                    if let Some((n, _)) = replay(bsc, shared, reverse, &[(first, 40)]) {
                        single = single.min(n);
                    }
                    for k in 1..40 {
                        if let Some((n, _)) =
                            replay(bsc, shared, reverse, &[(first, k), (!first, 40 - k)])
                        {
                            best = best.min(n);
                        }
                    }
                }
                assert!(best < single, "{chain} {shared:?} {reverse}");
                let mut pools = split_pools(chain, shared, reverse);
                let use_slip = contextual && chain == BASE;
                if use_slip {
                    pools[2] = slipstream();
                } else if contextual {
                    let lm = bsc_lm();
                    align_pair(&mut pools[0], &lm);
                    pools[2] = lm;
                }
                let factory = if use_slip {
                    SLIP_FACTORY.into()
                } else {
                    pools[1].v3.as_ref().unwrap().factory.clone()
                };
                let pair = pools[0].protocol.clone();
                let protocols: Vec<_> = pools.iter().map(|p| p.protocol.clone()).collect();
                let api = configured(pools, 2, 40);
                let mut req = request(chain, reverse);
                req["buyAmount"] = json!("40");
                if shared == Shared::Neither {
                    req[if reverse { "buyToken" } else { "sellToken" }] = json!(address(20));
                }
                let quote = api
                    .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
                    .await
                    .unwrap();
                let routes = quote["routes"].as_array().unwrap();
                assert_eq!(routes.len(), 2, "{chain} {shared:?} {reverse}");
                let branch = usize::from(!reverse && shared != Shared::Neither);
                let legs: Vec<_> = routes
                    .iter()
                    .map(|route| {
                        (
                            route["edges"][branch]["protocol"] == pair.as_str(),
                            route["amount_out"]
                                .as_str()
                                .unwrap()
                                .parse::<u64>()
                                .unwrap(),
                        )
                    })
                    .collect();
                assert_ne!(legs[0].0, legs[1].0);
                assert_eq!(legs[0].1 + legs[1].1, 40);
                let (paid, amounts) = replay(bsc, shared, reverse, &legs).unwrap();
                assert_eq!(paid, best);
                for (route, expected) in routes.iter().zip(amounts) {
                    assert_eq!(route["amounts"], json!(expected));
                }
                assert_eq!(quote["requiredSellAmount"], best.to_string());
                assert_eq!(quote["unusedInputBudget"], (10_000 - best).to_string());
                let quality = &quote["quality"];
                for protocol in protocols {
                    assert_eq!(
                        quality["pathPolicy"][protocol.as_str()],
                        if use_slip {
                            SLIP_ORDERED
                        } else {
                            "MIXED_PAIR_V3_ORDERED_ROUTES_EXTERNAL_CALLBACK_FUNDING"
                        }
                    );
                }
                assert_eq!(quality["allocationSearch"]["exhaustiveWithinGrid"], true);
                assert_eq!(quality["retainedAllocationScope"]["maxSplits"], 2);
                assert_eq!(
                    quality["retainedAllocationScope"]["gridPlanCountLowerBound"],
                    80
                );
                assert_eq!(
                    quality["singleRouteBaseline"]["selectedRawImprovement"],
                    (single - best).to_string()
                );
                check_plan(&req, &quote, &factory);
                req["maxSellAmount"] = json!((best - 1).to_string());
                assert_eq!(
                    api.quote_exact_out(serde_json::from_value(req).unwrap())
                        .await
                        .unwrap_err()
                        .0,
                    "EXACT_OUT_MAX_INPUT"
                );
            }
        }
    }
}
