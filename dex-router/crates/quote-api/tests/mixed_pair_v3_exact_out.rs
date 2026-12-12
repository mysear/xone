use serde_json::{json, Value};
use xone_domain::{hash, scope_hash, v2_swap, v3, Amount, Pool, Snapshot};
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
    configured(pools, 2, 4)
}

fn configured(pools: Vec<Pool>, splits: usize, parts: usize) -> Api {
    let chain = &pools[0].chain_key;
    let mut cfg = xone_config::load("../../config/config-test.yaml", "dex-router").unwrap();
    cfg.token = "mixed-pair-v3-regression".into();
    cfg.config.chains[0].key = chain.clone();
    cfg.config.routing.max_state_age_ms = 315360000000;
    cfg.config.routing.max_splits = splits;
    cfg.config.routing.split_parts = parts;
    cfg.config.api.quote_timeout_ms = 30000;
    let api = Api::new(cfg).unwrap();
    let mut snapshot = baseline(chain);
    if let Some(state) = pools.iter().find_map(|p| p.pancake_bsc_lm.as_ref()) {
        let block = &mut snapshot.reference.block;
        block.number_or_slot = state.ledger.block_number;
        block.hash.clone_from(&state.ledger.block_hash);
        block.timestamp_ms = state.ledger.timestamp * 1000;
    }
    snapshot.reference.scope_hash = scope_hash(&pools).unwrap();
    let mut versions: Vec<_> = pools.iter().map(|p| &p.adapter_version).collect();
    versions.sort();
    versions.dedup();
    snapshot.reference.adapter_set_hash = hash(&versions).unwrap();
    snapshot.pools = pools;
    api.replica.install_baseline(snapshot).unwrap();
    api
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

// Single price interval, both directions. Round the price movement first,
// then round the input delta and finally gross up for the pool fee.
fn lm_input(pool: &Pool, reverse: bool, out: u64) -> u64 {
    use num_bigint::BigUint;
    use num_traits::ToPrimitive;
    let core = &pool.pancake_bsc_lm.as_ref().unwrap().ledger.core;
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
    (net.to_u64().unwrap() * 1_000_000).div_ceil(1_000_000 - pool.fee_numerator)
}

async fn check_lm_path(lm: Pool, peer: Pool) {
    let pair = peer.v2.is_some();
    let path = api(vec![lm.clone(), peer.clone()]);
    let peer_input = |reverse, out| {
        if pair {
            pair_input("evm:56", reverse, out)
        } else {
            v3_input(out)
        }
    };
    for reverse in [false, true] {
        let mut req = request("evm:56", reverse);
        req[if reverse { "buyToken" } else { "sellToken" }] = json!(lm.token0);
        req[if reverse { "sellToken" } else { "buyToken" }] = json!(peer.token1);
        let (input, mid) = if reverse {
            let mid = lm_input(&lm, true, 1000);
            (peer_input(true, mid), mid)
        } else {
            let mid = peer_input(false, 1000);
            (lm_input(&lm, false, mid), mid)
        };
        req["maxSellAmount"] = json!(input.to_string());
        let quote = path
            .quote_exact_out(serde_json::from_value(req.clone()).unwrap())
            .await
            .unwrap();
        assert_eq!(quote["requiredSellAmount"], input.to_string());
        assert_eq!(quote["unusedInputBudget"], "0");
        let route = &quote["routes"][0];
        assert_eq!(
            route["amounts"],
            json!([input.to_string(), mid.to_string(), "1000"])
        );
        assert_eq!(route["edges"][usize::from(reverse)]["pool_id"], lm.pool_id);
        let policy = if pair {
            check_plan(&req, &quote, v3::PANCAKE_V3_BSC_FACTORY);
            POLICY
        } else {
            assert_eq!(route["factory"], v3::PANCAKE_V3_BSC_FACTORY);
            "SIMPLE_PATH_SINGLE_FACTORY_EXTERNAL_CALLBACK_FUNDING"
        };
        for protocol in [&lm.protocol, &peer.protocol] {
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
}

#[tokio::test]
async fn bsc_lm_paths_match_integer_deltas_with_both_pancake_peers() {
    let lm = bsc_lm();
    let [mut pair, cl] = pools("evm:56");
    pair.token0 = address(20);
    pair.token1 = address(30);
    align_pair(&mut pair, &lm);
    check_lm_path(lm.clone(), pair).await;
    check_lm_path(lm, cl).await;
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
    check_lm_path(lm, pair).await;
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
    for chain in CHAINS {
        let mut markets = split_pools(chain, Shared::Concentrated, false);
        set_balances(&mut markets[0], 3_000_000, 6_000_000, 0);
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
        if chain == "evm:56" {
            // At this size both 500 and 3000 ppm round to one fee unit.
            // The balanced LM variant has even more liquidity, so the
            // same out+2 replay applies to both visits to the shared pool.
            cases.push((Shared::Concentrated, true));
        }
        for (shared, use_lm) in cases {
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
                if use_lm {
                    let lm = bsc_lm();
                    align_pair(&mut pools[0], &lm);
                    pools[2] = lm;
                }
                let factory = pools[1].v3.as_ref().unwrap().factory.clone();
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
                        "MIXED_PAIR_V3_ORDERED_ROUTES_EXTERNAL_CALLBACK_FUNDING"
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
