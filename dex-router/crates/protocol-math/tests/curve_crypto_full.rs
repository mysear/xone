#[allow(dead_code)]
#[path = "support/v2_complete.rs"]
mod v2_complete;
#[allow(dead_code)]
#[path = "../src/work_budget.rs"]
mod work_budget;

#[allow(dead_code)]
#[path = "../src/curve_crypto.rs"]
mod curve_crypto;
#[allow(dead_code)]
#[path = "../src/curve_multi.rs"]
mod curve_multi;
use curve_crypto::*;
use num_bigint::BigUint;
use std::time::Instant;
fn n(s: &str) -> BigUint {
    s.parse().unwrap()
}
fn fixture() -> (
    Vec<BigUint>,
    Vec<BigUint>,
    CryptoParams,
    CryptoState,
    CryptoFullLedger,
) {
    let b = vec![n("1000000000000000000000000"); 2];
    let p = CryptoParams {
        amp: n("400000"),
        gamma: n("145000000000000"),
        mid_fee: n("3000000"),
        out_fee: n("30000000"),
        fee_gamma: n("230000000000000"),
        allowed_extra_profit: n("1000000000000000000"),
        adjustment_step: n("146000000000000"),
        admin_fee: n("5000000000"),
        ma_half_time: n("600"),
    };
    let s = CryptoState {
        invariant: n("2000000000000000000000000"),
        price_scale: n("1000000000000000000"),
        price_oracle: n("1000000000000000000"),
        last_prices: n("1000000000000000000"),
        last_prices_timestamp: 100,
        xcp_profit: n("1000000000000000000"),
        xcp_profit_a: n("1000000000000000000"),
        virtual_price: n("1000000000000000000"),
        not_adjusted: true,
        future_a_gamma_time: 0,
    };
    let l = CryptoFullLedger {
        total_supply: b[0].clone(),
        receiver_balance: n("0"),
        raw_balances: b.clone(),
        admin_receiver_enabled: true,
        ramp: None,
    };
    (b, vec![n("1"); 2], p, s, l)
}
#[test]
fn full_claim_replaces_legacy_boundary_and_gulps_donation() {
    let (b, r, p, s, mut l) = fixture();
    l.raw_balances[0] += n("1000000000000000000");
    let dx = n("100000000000000000000");
    assert!(quote_exact_in(&b, &r, &p, &s, &l.total_supply, 100, &dx, 0, 1).is_err());
    let q = quote_full_exact_in(&b, &r, &p, &s, &l, 100, &dx, 0, 1).unwrap();
    assert_eq!(q.next_balances, q.next_raw_balances);
    assert_eq!(q.next_balances[0], &l.raw_balances[0] + &dx);
    assert!(!q.next_pricing_state.not_adjusted);
    assert!(q.next_total_supply > l.total_supply);
    assert_eq!(q.next_receiver_balance, q.minted_admin);
}
#[test]
fn full_no_adjust_matches_legacy_and_leaves_donations_ungulped() {
    let (b, r, p, mut s, mut l) = fixture();
    s.not_adjusted = false;
    l.raw_balances[0] += n("123");
    let dx = n("100000000000000000000");
    let old = quote_exact_in(&b, &r, &p, &s, &l.total_supply, 161, &dx, 0, 1).unwrap();
    let q = quote_full_exact_in(&b, &r, &p, &s, &l, 161, &dx, 0, 1).unwrap();
    assert_eq!(q.amount_out, old.amount_out);
    assert_eq!(q.next_pricing_state, old.next_state);
    assert_eq!(&q.next_raw_balances[0] - &q.next_balances[0], n("123"));
    assert_eq!(q.minted_admin, n("0"));
}
fn state_from(v: &serde_json::Value) -> CryptoState {
    let s = |k: &str| n(v[k].as_str().unwrap());
    let t = |k: &str| v[k].as_str().unwrap().parse().unwrap();
    CryptoState {
        invariant: s("D"),
        price_scale: s("price_scale"),
        price_oracle: s("_price_oracle"),
        last_prices: s("last_prices"),
        last_prices_timestamp: t("last_prices_timestamp"),
        xcp_profit: s("xcp_profit"),
        xcp_profit_a: s("xcp_profit_a"),
        virtual_price: s("virtual_price"),
        not_adjusted: v["not_adjusted"] == "1",
        future_a_gamma_time: t("future_A_gamma_time"),
    }
}
fn vector(v: &serde_json::Value) -> Vec<BigUint> {
    v.as_array()
        .unwrap()
        .iter()
        .map(|v| n(v.as_str().unwrap()))
        .collect()
}
#[test]
fn original_exchange_and_original_lp_full_poststates() {
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../test/contracts/curve-crypto-full.json");
    let data: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let cases = data["cases"].as_array().unwrap();
    assert!(cases.len() >= 40);
    let mut success = 0;
    let mut reverted = 0;
    let mut adjusted = 0;
    let mut minted = 0;
    for c in cases {
        let name = c["name"].as_str().unwrap();
        let pv = |k: &str| n(c["params"][k].as_str().unwrap());
        let p = CryptoParams {
            amp: pv("amp"),
            gamma: pv("gamma"),
            mid_fee: pv("mid_fee"),
            out_fee: pv("out_fee"),
            fee_gamma: pv("fee_gamma"),
            allowed_extra_profit: pv("allowed_extra_profit"),
            adjustment_step: pv("adjustment_step"),
            admin_fee: pv("admin_fee"),
            ma_half_time: pv("ma_half_time"),
        };
        let s = state_from(&c["state"]);
        let r = vector(&c["precisions"]);
        let b = vector(&c["balances"]);
        let l = CryptoFullLedger {
            total_supply: n(c["total_supply"].as_str().unwrap()),
            receiver_balance: n(c["receiver_balance"].as_str().unwrap()),
            raw_balances: vector(&c["raw_balances"]),
            admin_receiver_enabled: c["admin_receiver_enabled"].as_bool().unwrap(),
            ramp: if c["ramp"].is_null() {
                None
            } else {
                Some(CryptoRamp {
                    initial_amp: n(c["ramp"]["initial_amp"].as_str().unwrap()),
                    initial_gamma: n(c["ramp"]["initial_gamma"].as_str().unwrap()),
                    initial_time: c["ramp"]["initial_time"].as_u64().unwrap(),
                })
            },
        };
        let before = (b.clone(), s.clone(), l.clone());
        let time = c["timestamp"].as_u64().unwrap();
        let result = if c["operation"] == "claim_admin_fees" {
            quote_full_claim_admin(&r, &p, &s, &l, time)
        } else {
            quote_full_exact_in(
                &b,
                &r,
                &p,
                &s,
                &l,
                time,
                &n(c["input"].as_str().unwrap()),
                c["index_in"].as_u64().unwrap() as usize,
                c["index_out"].as_u64().unwrap() as usize,
            )
        };
        assert_eq!((b, s.clone(), l.clone()), before, "inputs mutated {name}");
        let e = &c["expected"];
        if e["reverted"] == true {
            assert!(result.is_err(), "must revert {name}: {result:?}");
            reverted += 1;
            continue;
        }
        let q = result.unwrap_or_else(|e| panic!("{name}: {e:?}"));
        assert_eq!(
            q.amount_out,
            n(e["amount_out"].as_str().unwrap()),
            "amount {name}"
        );
        assert_eq!(
            q.next_pricing_state,
            state_from(&e["state"]),
            "state {name}"
        );
        assert_eq!(q.next_balances, vector(&e["balances"]), "balances {name}");
        assert_eq!(
            q.next_raw_balances,
            vector(&e["raw_balances"]),
            "raw {name}"
        );
        assert_eq!(
            q.next_total_supply,
            n(e["total_supply"].as_str().unwrap()),
            "supply {name}"
        );
        assert_eq!(
            q.next_receiver_balance,
            n(e["receiver_balance"].as_str().unwrap()),
            "receiver {name}"
        );
        assert_eq!(
            q.minted_admin,
            n(e["minted_admin"].as_str().unwrap()),
            "mint {name}"
        );
        if q.next_pricing_state.price_scale != s.price_scale {
            adjusted += 1;
        }
        if q.minted_admin > n("0") {
            minted += 1;
        }
        success += 1;
    }
    assert!(success >= 25);
    assert!(reverted >= 6);
    assert!(adjusted >= 2);
    assert!(minted >= 6);
}
#[test]
fn full_ledger_rejections_leave_inputs_unchanged() {
    let (b, r, p, s, mut l) = fixture();
    l.raw_balances[1] = n("0");
    let copy = l.clone();
    assert!(
        quote_full_exact_in(&b, &r, &p, &s, &l, 100, &n("100000000000000000000"), 0, 1).is_err()
    );
    assert_eq!(l, copy);
    l.raw_balances = b.clone();
    l.receiver_balance = l.total_supply.clone() + n("1");
    assert!(
        quote_full_exact_in(&b, &r, &p, &s, &l, 100, &n("100000000000000000000"), 0, 1).is_err()
    );
}

#[test]
fn full_exact_out_replays_exact_in_and_proves_local_minimum_both_directions() {
    let (balances, precisions, params, mut state, ledger) = fixture();
    state.not_adjusted = false;
    let input = n("1000000000000");
    for (i, j) in [(0, 1), (1, 0)] {
        let exact_in = quote_full_exact_in(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &input,
            i,
            j,
        )
        .unwrap();
        let exact_out = quote_full_exact_out(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &exact_in.amount_out,
            i,
            j,
        )
        .unwrap();
        assert!(exact_out.evaluations <= 48);
        let replay = quote_full_exact_in(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &exact_out.amount_in,
            i,
            j,
        )
        .unwrap();
        assert_eq!(exact_out.amount_out, replay.amount_out);
        assert_eq!(exact_out.next_balances, replay.next_balances);
        assert_eq!(exact_out.next_raw_balances, replay.next_raw_balances);
        assert_eq!(exact_out.next_pricing_state, replay.next_pricing_state);
        let previous = exact_out.amount_in.clone() - n("1");
        let previous_quote = quote_full_exact_in(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &previous,
            i,
            j,
        )
        .unwrap();
        assert!(previous_quote.amount_out < exact_in.amount_out);
    }
}

#[test]
fn full_exact_out_rejects_zero_and_unreachable_targets() {
    let (balances, precisions, params, mut state, ledger) = fixture();
    state.not_adjusted = false;
    assert_eq!(
        quote_full_exact_out(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &n("0"),
            0,
            1,
        )
        .unwrap_err()
        .0,
        "CURVE_EXACT_OUT_ZERO"
    );
    assert_eq!(
        quote_full_exact_out(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &balances[1],
            0,
            1,
        )
        .unwrap_err()
        .0,
        "CURVE_EXACT_OUT_UNREACHABLE"
    );
}

#[test]
fn full_exact_out_charges_the_existing_work_budget() {
    let (balances, precisions, params, mut state, ledger) = fixture();
    state.not_adjusted = false;
    let output = n("999699656916");
    let (result, usage) = work_budget::with_traversal_budget(1, || {
        quote_full_exact_out(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &output,
            0,
            1,
        )
    })
    .unwrap();
    assert_eq!(result.unwrap_err().0, "TRAVERSAL_BUDGET_EXHAUSTED");
    assert_eq!(usage.consumed, 1);
}

#[test]
fn full_exact_out_propagates_deadline_interrupts() {
    let (balances, precisions, params, mut state, ledger) = fixture();
    state.not_adjusted = false;
    let deadline = std::time::Instant::now();
    let result = work_budget::with_traversal_deadline(deadline, || {
        quote_full_exact_out(
            &balances,
            &precisions,
            &params,
            &state,
            &ledger,
            100,
            &n("1000000000"),
            0,
            1,
        )
    });
    assert_eq!(result.unwrap_err().0, "BUDGET_EXHAUSTED");
}

#[test]
#[ignore]
fn release_exact_out_records_evaluations_and_latency() {
    let (balances, precisions, params, mut state, ledger) = fixture();
    state.not_adjusted = false;
    let input = n("1000000000000");
    let start = Instant::now();
    let exact_in = quote_full_exact_in(
        &balances, &precisions, &params, &state, &ledger, 100, &input, 0, 1,
    )
    .unwrap();
    let exact_in_ns = start.elapsed().as_nanos();
    let start = Instant::now();
    let exact_out = quote_full_exact_out(
        &balances,
        &precisions,
        &params,
        &state,
        &ledger,
        100,
        &exact_in.amount_out,
        0,
        1,
    )
    .unwrap();
    let exact_out_ns = start.elapsed().as_nanos();
    println!(
        "curve_crypto_exact_out release exact_in_ns={} exact_out_ns={} evaluations={}",
        exact_in_ns, exact_out_ns, exact_out.evaluations
    );
}
#[test]
fn ramp_requires_origin_and_checks_timestamp_underflow() {
    let (b, r, p, mut s, mut l) = fixture();
    s.future_a_gamma_time = 200;
    assert!(
        quote_full_exact_in(&b, &r, &p, &s, &l, 150, &n("100000000000000000000"), 0, 1).is_err()
    );
    l.ramp = Some(CryptoRamp {
        initial_amp: p.amp.clone(),
        initial_gamma: p.gamma.clone(),
        initial_time: 160,
    });
    assert!(
        quote_full_exact_in(&b, &r, &p, &s, &l, 150, &n("100000000000000000000"), 0, 1).is_err()
    );
}

#[test]
fn exact_out_handles_ramp_start_and_end_timestamps() {
    let (b, r, p, mut s, mut l) = fixture();
    s.not_adjusted = false;
    s.future_a_gamma_time = 200;
    l.ramp = Some(CryptoRamp {
        initial_amp: p.amp.clone(),
        initial_gamma: p.gamma.clone(),
        initial_time: 100,
    });
    for timestamp in [100, 200] {
        let exact_in = quote_full_exact_in(
            &b,
            &r,
            &p,
            &s,
            &l,
            timestamp,
            &n("1000000000000"),
            0,
            1,
        )
        .unwrap_or_else(|error| panic!("ramp timestamp {timestamp}: {error}"));
        let exact_out = quote_full_exact_out(
            &b,
            &r,
            &p,
            &s,
            &l,
            timestamp,
            &exact_in.amount_out,
            0,
            1,
        )
        .unwrap_or_else(|error| panic!("ramp exact-out timestamp {timestamp}: {error}"));
        assert!(exact_out.evaluations <= 48);
        let replay = quote_full_exact_in(
            &b,
            &r,
            &p,
            &s,
            &l,
            timestamp,
            &exact_out.amount_in,
            0,
            1,
        )
        .unwrap();
        assert_eq!(exact_out.amount_out, replay.amount_out);
        assert_eq!(exact_out.next_balances, replay.next_balances);
        assert_eq!(exact_out.next_pricing_state, replay.next_pricing_state);
    }
}

#[test]
fn exact_out_near_balance_is_reachable_or_explicitly_unreachable() {
    let (b, r, p, mut s, l) = fixture();
    s.not_adjusted = false;
    let target = &b[1] - n("1");
    let result = quote_full_exact_out(&b, &r, &p, &s, &l, 100, &target, 0, 1);
    assert_eq!(result.unwrap_err().0, "CURVE_EXACT_OUT_UNREACHABLE");
}
