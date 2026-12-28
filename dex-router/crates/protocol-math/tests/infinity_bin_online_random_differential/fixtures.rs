//! Calibrate the test oracle before it supplies any random expectations.
//! Only the exact-out and service banks contain Vault projections. The wire
//! corpus contains a snapshot, not a trade. The other corpora exercise BinPool.
use super::{model, random};
use num_bigint::BigUint;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::OnceLock;
use xone_domain::{infinity_bin::InfinityBinEntry, Amount, Pool};
use xone_protocol_math::infinity_bin_multi::{BinFill, BinReserves, MultiBinState};

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../test/contracts/{name}.json",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

fn rows(value: &Value, n: usize) -> &[Value] {
    let array = value.as_array().unwrap();
    assert_eq!(array.len(), n);
    array
}

fn amount(v: &Value) -> BigUint {
    v.as_str().unwrap().parse().unwrap()
}

fn number(v: &Value) -> u32 {
    v.as_u64().unwrap().try_into().unwrap()
}

fn pool(v: &Value) -> Pool {
    serde_json::from_value(v.clone()).unwrap()
}

pub fn wire() -> Pool {
    static TEMPLATE: OnceLock<Pool> = OnceLock::new();
    TEMPLATE
        .get_or_init(|| {
            let f = fixture("infinity-bin-wire");
            let bytes = hex::decode(f["protobuf_hex"].as_str().unwrap()).unwrap();
            assert_eq!(hex::encode(Sha256::digest(bytes)), f["protobuf_sha256"]);
            let p = pool(&rows(&f["snapshot"]["pools"], 1)[0]);
            p.validate().unwrap();
            p
        })
        .clone()
}

fn deltas(e: &Value, left: bool, input: &Amount, output: &Amount, protocol: &BigUint, fee: u32) {
    assert_eq!(
        e[if left { "delta0" } else { "delta1" }],
        format!("-{input}")
    );
    assert_eq!(
        e[if left { "delta1" } else { "delta0" }],
        output.to_string()
    );
    assert_eq!(e["protocol_amount"], protocol.to_string());
    assert_eq!(e["swap_fee"], fee);
}

fn single() {
    let f = fixture("singleton-advanced-bin-quotes");
    let mut ok = 0;
    for c in rows(&f["cases"], 180) {
        let s = &c["state"];
        let id = number(&s["active_id"]);
        let state = MultiBinState {
            active_id: id,
            bin_step: number(&s["bin_step"]).try_into().unwrap(),
            lp_fee: number(&s["lp_fee"]),
            protocol_fee0: number(&s["protocol_fee0"]),
            protocol_fee1: number(&s["protocol_fee1"]),
            max_steps: 1,
            tree_min_id: 0,
            tree_max_id: 0xffffff,
            bins: [(
                id,
                BinReserves {
                    reserve0: Amount(amount(&s["reserve0"])),
                    reserve1: Amount(amount(&s["reserve1"])),
                },
            )]
            .into(),
        };
        let e = &c["expected"];
        let input = amount(&c["input"]);
        let result = model::core(
            &state,
            None,
            &input,
            c["zero_for_one"].as_bool().unwrap(),
            false,
        );
        if e["reverted"] == true {
            // This corpus provides a boolean, no native selector.
            assert_eq!(
                result.unwrap_err(),
                if input == BigUint::from(1u8) {
                    "INFINITY_BIN_ZERO_OUTPUT"
                } else {
                    "INFINITY_BIN_OUT_OF_LIQUIDITY"
                }
            );
        } else {
            let q = result.unwrap();
            assert_eq!(q.amount_out.to_string(), e["amount_out"]);
            assert_eq!(q.protocol_amount.to_string(), e["protocol_amount"]);
            assert_eq!(q.swap_fee, e["swap_fee"]);
            assert_eq!(q.bin_fills[0].price_x128.to_string(), e["price_x128"]);
            assert_eq!(q.next_state.bins[&id].reserve0.to_string(), e["reserve0"]);
            assert_eq!(q.next_state.bins[&id].reserve1.to_string(), e["reserve1"]);
            ok += 1;
        }
    }
    assert_eq!(ok, 60);
}

fn revert_code(e: &Value, name: &str, input: &BigUint) -> &'static str {
    // PackedUint128Math.add and safe casts share selectors between several
    // failure sites. In the signed-bound cases the API checks magnitude first.
    match &e["revert_data"].as_str().unwrap()[..10] {
        "0x19f7ff4a" => "INFINITY_BIN_ZERO_OUTPUT",
        "0x96aa65ad" => "INFINITY_BIN_OUT_OF_LIQUIDITY",
        "0x3b74b31a" => "INFINITY_BIN_PRICE_RANGE",
        "0x2d54cbbe" | "0x93dafdf1" if input.bits() >= 128 => "INFINITY_BIN_INPUT",
        "0x2d54cbbe" => "INFINITY_BIN_MAX_LIQUIDITY",
        "0x16692de9" if name.starts_with("reserve-overflow/") => "INFINITY_BIN_RESERVE_OVERFLOW",
        "0x93dafdf1" if name.starts_with("isolated-signed-output/") => "INFINITY_BIN_OUTPUT_WIDTH",
        "0x16692de9" | "0x93dafdf1" | "0x4e487b71" => "INFINITY_BIN_AMOUNT_WIDTH",
        "0x63f1e01f" => "INFINITY_BIN_LIQUIDITY_OVERFLOW",
        other => panic!("unmapped revert {other} in {name}"),
    }
}

fn fill(f: &BinFill, e: &Value, service: bool) {
    let (id, price, fee) = if service {
        ("bin_id", "price", "fee_amount")
    } else {
        ("id", "price_x128", "total_fee")
    };
    assert_eq!(f.id, e[id]);
    assert_eq!(f.price_x128.to_string(), e[price]);
    assert_eq!(f.amount_in.to_string(), e["amount_in"]);
    assert_eq!(f.amount_out.to_string(), e["amount_out"]);
    assert_eq!(f.total_fee.to_string(), e[fee]);
    assert_eq!(f.protocol_amount.to_string(), e["protocol_amount"]);
}

fn multi() {
    let f = fixture("infinity-bin-multi");
    let (mut ok, mut reverted, mut budget) = (0, 0, 0);
    let mut totals = [BigUint::default(), BigUint::default()];
    for c in rows(&f["cases"], 326) {
        let name = c["name"].as_str().unwrap();
        if name.ends_with("/0") {
            totals = [BigUint::default(), BigUint::default()];
        }
        let mut state: MultiBinState = serde_json::from_value(c["state"].clone()).unwrap();
        let input = amount(&c["input"]);
        let left = c["zero_for_one"].as_bool().unwrap();
        let e = &c["expected"];
        let post = &e["post"];
        let run = |s: &MultiBinState| model::core(s, None, &input, left, false);
        if e["native_reverted"] == true {
            assert_eq!(
                run(&state).unwrap_err(),
                revert_code(e, name, &input),
                "{name}"
            );
            reverted += 1;
        } else {
            if let Some(reason) = e["support_rejection"].as_str() {
                assert_eq!(run(&state).unwrap_err(), reason);
                // Native execution had no local work cap. Check that trace too.
                state.max_steps = number(&e["steps"]);
                budget += 1;
            } else {
                ok += 1;
            }
            let q = run(&state).unwrap_or_else(|code| panic!("{name} {code}"));
            deltas(
                e,
                left,
                &q.consumed_in,
                &q.amount_out,
                &q.protocol_amount.0,
                q.swap_fee,
            );
            assert_eq!(q.consumed_in.to_string(), e["consumed_in"]);
            assert_eq!(q.remaining_in.to_string(), e["remaining_in"]);
            assert_eq!(q.amount_out.to_string(), e["amount_out"]);
            assert_eq!(q.steps, e["steps"]);
            for (actual, expected) in q
                .bin_fills
                .iter()
                .zip(rows(&e["bin_fills"], q.bin_fills.len()))
            {
                fill(actual, expected, false);
            }
            totals[usize::from(!left)] += q.protocol_amount.0;
            state = q.next_state;
        }
        assert_eq!(post["protocol0"], totals[0].to_string());
        assert_eq!(post["protocol1"], totals[1].to_string());
        assert_eq!(post["active_id"], state.active_id);
        assert_eq!(post["bins"], json!(state.bins));
        assert_eq!(post["membership"], json!(vec![true; state.bins.len()]));
    }
    assert_eq!((ok, reverted, budget), (234, 90, 2));
}

fn check_native(q: &model::Outcome, left: bool, e: &Value) {
    let s = &q.swap;
    deltas(e, left, &s.consumed_in, &s.amount_out, &q.protocol, q.fee);
    assert_eq!(s.remaining_in, Amount::zero());
    assert_eq!(
        s.next_pool.infinity_bin.as_ref().unwrap().active_id,
        e["post"]["active_id"]
    );
}

fn exact_case(c: &Value) -> Option<Pool> {
    let p = pool(&c["pool"]);
    let left = c["zeroForOne"].as_bool().unwrap();
    let target = amount(&c["target"]);
    let result = model::quote(&p, &target, left, true);
    let e = &c["native"];
    assert_eq!(e["passed"], c["passed"]);
    let projection = |p: &Pool, expected: &Value| {
        let s = p.infinity_bin.as_ref().unwrap();
        assert_eq!(s.active_id, expected["active_id"]);
        assert_eq!(json!(s.bins), expected["bins"]);
        assert_eq!(json!(s.detached_active), expected["detached_active"]);
    };
    projection(&p, &e["pre"]);
    if c["passed"] == true {
        let q = result.unwrap_or_else(|code| panic!("{} {code}", c["name"]));
        check_native(&q, left, e);
        assert_eq!(q.swap.consumed_in.to_string(), c["requiredInput"]);
        assert_eq!(q.swap.amount_out.0, target);
        assert_eq!(q.swap.next_pool, pool(&c["after"]));
        projection(&q.swap.next_pool, &e["post"]);
        assert_eq!(e["pre"]["tree"], e["post"]["tree"]);
        Some(q.swap.next_pool)
    } else {
        assert_eq!(e["revert_data"], "0x96aa65ad");
        assert_eq!(result.unwrap_err(), "INFINITY_BIN_OUT_OF_LIQUIDITY");
        assert_eq!(e["pre"], e["post"]);
        None
    }
}

fn exact_out() {
    let f = fixture("infinity-bin-exact-out");
    let mut successes = 0;
    for c in rows(&f["cases"], 264) {
        successes += usize::from(exact_case(c).is_some());
    }
    assert_eq!(successes, 219);
    for seq in rows(&f["sequences"], 18)
        .iter()
        .chain(rows(&f["ordered"], 2))
    {
        let ordered = seq.get("pool").is_some();
        let steps = rows(&seq["steps"], if ordered { 3 } else { 4 });
        let mut previous = pool(&steps[0]["pool"]);
        let mut total = BigUint::default();
        let mut target = BigUint::default();
        if ordered {
            assert_eq!(previous, pool(&seq["pool"]));
        }
        for c in steps {
            assert_eq!(previous, pool(&c["pool"]));
            previous = exact_case(c).unwrap();
            total += amount(&c["requiredInput"]);
            target += amount(&c["target"]);
            if ordered {
                assert_eq!(c["zeroForOne"], seq["zeroForOne"]);
            }
        }
        if ordered {
            assert_eq!(total, amount(&seq["requiredInput"]));
            assert_eq!(target, amount(&seq["target"]));
        }
    }
    for grid in rows(&f["grids"], 2) {
        let mut costs = Vec::new();
        let mut proposals = 0;
        for row in rows(&grid["rows"], 5) {
            let mut total = BigUint::default();
            let mut target = BigUint::default();
            for c in row["proposals"].as_array().unwrap() {
                assert!(rows(&grid["pools"], 2).contains(&c["pool"]));
                assert_eq!(c["zeroForOne"], grid["zeroForOne"]);
                exact_case(c).unwrap();
                total += amount(&c["requiredInput"]);
                target += amount(&c["target"]);
                proposals += 1;
            }
            assert_eq!(total, amount(&row["requiredInput"]));
            assert_eq!(target, amount(&grid["target"]));
            costs.push(total);
        }
        assert_eq!(proposals, 8);
        assert_eq!(
            costs.into_iter().min().unwrap(),
            amount(&grid["bestRequiredInput"])
        );
    }
}

fn entries(native: &Value) -> (Vec<InfinityBinEntry>, Option<InfinityBinEntry>) {
    let entry = |b: &Value| InfinityBinEntry {
        id: number(&b["id"]),
        reserve0: Amount(amount(&b["reserve0"])),
        reserve1: Amount(amount(&b["reserve1"])),
        total_shares: Amount(amount(&b["total_shares"])),
    };
    let mut bins: Vec<_> = native["bins"]
        .as_object()
        .unwrap()
        .values()
        .map(entry)
        .collect();
    bins.sort_by_key(|b| b.id);
    let detached = &native["detached_active"];
    (bins, (!detached.is_null()).then(|| entry(detached)))
}

fn detached() {
    let f = fixture("infinity-bin-detached");
    let (mut kept, mut left_tree_dust, mut regular, mut reverted) = (0, 0, 0, 0);
    for c in rows(&f["cases"], 16) {
        // InfinityBinDetached.seed assigns the owner shares - 1000. Burning
        // the entire position leaves that locked supply at the original id.
        let burn = &c["burn"];
        let id = number(&burn["id"]);
        let old = &burn["pre"]["bins"][id.to_string()];
        let mut state = &burn["expected"]["post"];
        let dust = &state["detached_active"];
        assert_eq!(dust["id"], id);
        assert_eq!(state["active_id"], id);
        assert_eq!(dust["in_tree"], false);
        assert_eq!(dust["total_shares"], "1000");
        assert_eq!(dust["position_share"], "0");
        let supply = amount(&old["total_shares"]);
        let burned = amount(&burn["shares"]);
        assert_eq!(&supply - &burned, amount(&dust["total_shares"]));
        for (reserve, delta) in [("reserve0", "delta0"), ("reserve1", "delta1")] {
            let removed = amount(&old[reserve]) * &burned / &supply;
            assert_eq!(removed, amount(&burn["expected"][delta]));
            assert_eq!(amount(&old[reserve]) - removed, amount(&dust[reserve]));
        }

        // Supply only the missing identity and cash envelope. The burn
        // harness observes native bin state and deltas, not Vault balances.
        let mut p = wire();
        let s = p.infinity_bin.as_mut().unwrap();
        s.active_id = id;
        s.bin_step = number(&state["bin_step"]);
        s.lp_fee = number(&state["lp_fee"]);
        s.protocol_fee0 = number(&state["protocol_fee0"]);
        s.protocol_fee1 = number(&state["protocol_fee1"]);
        (s.bins, s.detached_active) = entries(state);
        s.app_reserve0 = Amount(1_000_000_000_000u64.into());
        s.app_reserve1 = Amount(2_000_000_000_000u64.into());
        random::rebuild(&mut p);
        p.validate().unwrap();
        for t in rows(&c["trades"], 3) {
            assert_eq!(state, &t["state"]);
            let input = amount(&t["amount_in"]);
            let left = t["zero_for_one"].as_bool().unwrap();
            let e = &t["expected"];
            let post = &e["post"];
            let result = model::quote(&p, &input, left, false);
            if e["native_reverted"] == true {
                assert_eq!(
                    result.unwrap_err(),
                    revert_code(e, t["label"].as_str().unwrap(), &input)
                );
                assert_eq!(state, post);
                reverted += 1;
            } else {
                let q = result.unwrap();
                check_native(&q, left, e);
                assert_eq!(q.swap.consumed_in.0, input);
                assert_eq!(q.swap.amount_out.to_string(), e["amount_out"]);
                assert_eq!(state["tree"], post["tree"]);
                let next = q.swap.next_pool.infinity_bin.as_ref().unwrap();
                let (bins, detached) = entries(post);
                assert_eq!(next.bins, bins);
                assert_eq!(next.detached_active, detached);
                match (state["detached_active"].is_object(), detached) {
                    (true, Some(b)) => {
                        assert_eq!((b.id, b.total_shares.0), (id, 1000u32.into()));
                        kept += 1;
                    }
                    (true, None) => {
                        assert_ne!(next.active_id, id);
                        assert!(next.bins.iter().all(|b| b.id != id));
                        left_tree_dust += 1;
                    }
                    (false, None) => regular += 1,
                    (false, Some(_)) => panic!("tree traversal restored a burned bin"),
                }
                p = q.swap.next_pool;
            }
            state = post;
        }
    }
    assert_eq!((kept, left_tree_dust, regular, reverted), (15, 8, 16, 9));
}

fn service_pool(bank: &Value, id: &Value) -> Pool {
    let item = rows(&bank["items"], 2)
        .iter()
        .find(|i| &i["pool"]["infinity_bin"]["pool_id"] == id)
        .unwrap();
    pool(&item["pool"])
}

fn service() {
    let service = fixture("infinity-bin-service");
    let pools = fixture("infinity-bin-pools");
    assert_eq!(service["trades"], pools["trades"]);
    let banks = rows(&pools["banks"], 5);
    let rpc = rows(&service["RPCbanks"], 5);
    for (bank, raw) in banks.iter().zip(rpc) {
        assert_eq!(bank["id"], raw["id"]);
        assert_eq!(bank["block"], raw["block"]);
        for native in rows(&raw["pools"], 2) {
            let p = service_pool(bank, &native["pool_id"]);
            let s = p.infinity_bin.as_ref().unwrap();
            assert_eq!(s.active_id, native["active_id"]);
            assert_eq!(s.lp_fee, native["lp_fee"]);
            assert_eq!(
                s.protocol_fee0 | (s.protocol_fee1 << 12),
                native["protocol_fee"]
            );
            assert_eq!(s.bins.len(), native["bins"].as_object().unwrap().len());
            for b in &s.bins {
                let v = &native["bins"][b.id.to_string()];
                assert_eq!(b.reserve0.to_string(), v["reserve0"]);
                assert_eq!(b.reserve1.to_string(), v["reserve1"]);
                assert_eq!(b.total_shares.to_string(), v["total_shares"]);
            }
            for (token, app, fees) in [
                (&p.token0, &s.app_reserve0, &s.protocol_fees0),
                (&p.token1, &s.app_reserve1, &s.protocol_fees1),
            ] {
                assert_eq!(app.to_string(), raw["app_reserves"][token]);
                assert_eq!(fees.to_string(), raw["protocol_fees"][token]);
            }
        }
    }
    for (i, t) in rows(&service["trades"], 4).iter().enumerate() {
        assert_eq!(banks[i]["id"], t["pre_bank"]);
        assert_eq!(banks[i + 1]["id"], t["post_bank"]);
        let p = service_pool(&banks[i], &t["pool_id"]);
        let after = service_pool(&banks[i + 1], &t["pool_id"]);
        let left = t["zero_for_one"].as_bool().unwrap();
        let input = amount(&t["amount_in"]);
        let mut q = model::quote(&p, &input, left, false).unwrap();
        let e = &t["expected"];
        assert!(rows(&rpc[i + 1]["pools"], 2).contains(&e["post"]));
        check_native(&q, left, e);
        assert_eq!(q.swap.consumed_in.0, input);
        assert_eq!(q.swap.amount_out.to_string(), e["amount_out"]);
        let mut trace = q.fills.iter();
        let mut fees = BigUint::default();
        for visit in rows(&e["bin_fills"], q.steps as usize) {
            let id = number(&visit["bin_id"]);
            let step = p.infinity_bin.as_ref().unwrap().bin_step;
            assert_eq!(
                model::price(id, step.try_into().unwrap()).unwrap(),
                amount(&visit["price"])
            );
            for (s, key) in [(&p, "pre"), (&after, "post")] {
                let b = s
                    .infinity_bin
                    .as_ref()
                    .unwrap()
                    .bins
                    .iter()
                    .find(|b| b.id == id)
                    .unwrap();
                assert_eq!(b.reserve0.to_string(), visit[key]["reserve0"]);
                assert_eq!(b.reserve1.to_string(), visit[key]["reserve1"]);
            }
            // InfinityBinServiceMath.fill also reports empty visits.
            if visit["amount_in"] == "0" {
                assert_eq!(visit["amount_out"], "0");
                assert_eq!(visit["fee_amount"], "0");
                assert_eq!(visit["protocol_amount"], "0");
            } else {
                let actual = trace.next().unwrap();
                fill(actual, visit, true);
                fees += &actual.total_fee.0;
            }
        }
        assert!(trace.next().is_none());
        assert_eq!(fees.to_string(), e["fee_amount"]);
        // Quotes stay at the source block. The next bank was mined later.
        let block = &rpc[i + 1]["block"];
        let next = q.swap.next_pool.infinity_bin.as_mut().unwrap();
        next.block_number = block["num"].as_u64().unwrap();
        next.block_hash = block["hash"].as_str().unwrap().to_owned();
        next.timestamp = block["timestamp"].as_u64().unwrap();
        assert_eq!(q.swap.next_pool, after);
    }
}

pub fn calibrate() {
    wire();
    single();
    multi();
    detached();
    exact_out();
    service();
    println!(
        "Infinity Bin fixtures passed: wire 1, single 180 (60 filled), \
         multi 326 (234 filled, 90 reverts, 2 capped), detached 16 burns/48 trades \
         (15 stayed, 8 left, 16 regular, 9 reverted), exact-out 264 (219 filled) + \
         72 sequence/6 ordered/16 grid proposals, service/pools 5 banks/4 trades"
    );
}
