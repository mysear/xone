use super::{
    calibrated, check, fixtures, invalid, model,
    random::{rebuild, Rng},
};
use num_bigint::BigUint;
use num_traits::{One, Zero};
use std::{
    collections::{BTreeMap, BTreeSet},
    time::Instant,
};
use xone_domain::{infinity_bin::InfinityBinState, Amount, Pool};
use xone_protocol_math::work_budget::{with_traversal_budget, with_traversal_deadline};

// infinity-bin-exact-out/Reference.sol::execute requires a positive target.
// InfinitySingleSwap.sol::execute also rejects a zero limit, and lockAcquired
// rejects outputDelta <= 0. The +7 hook adjustment must not hide a zero target.
#[test]
fn hooked_zero_target_must_fail_before_hook_adjustment() {
    let mut pool = fixtures::wire();
    let state = pool.infinity_bin.as_mut().unwrap();
    state.hook_model = xone_domain::singleton::INFINITY_SETTLEMENT_HOOK_MODEL.into();
    state.hooks = format!("0x{:040x}", 77);
    state.bins.retain(|b| b.id == state.active_id);
    rebuild(&mut pool);
    pool.validate().unwrap();
    let direct =
        xone_protocol_math::infinity_bin_online::quote_exact_out(&pool, &Amount::zero(), true)
            .map(|q| (q.consumed_in, q.amount_out, q.next_pool != pool));
    let routed = xone_protocol_math::quote_exact_out(&pool, &Amount::zero(), true)
        .map(|q| (q.amount_in, q.amount_out, q.next_pool != pool));
    assert_eq!(direct, routed);
    assert_eq!(direct, Err(xone_domain::err("INFINITY_BIN_INPUT")));
}

// The public API always builds a complete tree from validated entries. This
// excludes core-only COMPLETE_TREE_REQUIRED and STATE. Both kernels either
// consume the entire request with positive output or return an error. Neither
// removes a tree member. Hence PARTIAL_FILL, INSUFFICIENT_OUTPUT and POSTSTATE
// have no witness in a valid online call.
#[derive(Default)]
struct Rejections(BTreeMap<&'static str, BTreeSet<String>>);

impl Rejections {
    fn record(&mut self, pool: &Pool, code: &'static str) {
        self.0.entry(code).or_default().insert(pool.pool_id.clone());
    }

    fn expect(&mut self, pool: &Pool, amount: &BigUint, left: bool, out: bool, code: &'static str) {
        assert_eq!(check(pool, amount, left, out).unwrap_err(), code);
        self.record(pool, code);
    }

    fn report(self, n: usize) {
        assert_eq!(self.0.len(), n);
        for (code, pools) in self.0 {
            println!("{code}: {} distinct rejected pools", pools.len());
            assert!(pools.len() >= 10, "{code}");
        }
    }
}

fn state(pool: &mut Pool) -> &mut InfinityBinState {
    pool.infinity_bin.as_mut().unwrap()
}

#[test]
fn one_admission_fault_per_random_state() {
    calibrated();
    let mut rng = Rng::new(0xb53a_31c4_651f_702d);
    let mut seen = Rejections::default();
    // A second model in an otherwise valid pool. A complete V2 ledger also
    // triggers the earlier validate_v2_complete guard.
    let wire: serde_json::Value = serde_json::from_str(include_str!(
        "../../../../test/contracts/v2-complete-wire.json"
    ))
    .unwrap();
    let v2: xone_domain::protocols::V2State =
        serde_json::from_value(wire["cases"][0]["snapshot"]["pools"][0]["v2"].clone()).unwrap();
    for _ in 0..16 {
        let hooked = rng.bit();
        let pool = rng.pool(hooked, true);
        pool.validate().unwrap();
        let left = rng.bit();
        let out = rng.bit();
        let request = rng.amount(16) + 1_000_000u32;
        check(&pool, &request, left, out).unwrap();
        let mut fault = |code, change: &dyn Fn(&mut Pool)| {
            let mut bad = pool.clone();
            change(&mut bad);
            assert_eq!(bad.validate().unwrap_err().0, code);
            invalid(&bad, &request, left, out, code);
            seen.record(&pool, code);
        };
        fault("V2_SWAP_PROFILE_MISMATCH", &|p| p.v2 = Some(v2.clone()));
        fault("POOL_MODEL_AMBIGUOUS", &|p| {
            p.v2 = Some(xone_domain::protocols::V2State {
                swap: None,
                ..v2.clone()
            })
        });
        fault("INFINITY_BIN_STATE_REQUIRED", &|p| p.infinity_bin = None);
        fault("INFINITY_BIN_PROFILE_MISMATCH", &|p| {
            p.protocol = "curve-plain2-basic".into()
        });
        fault("INFINITY_BIN_PROFILE", &|p| p.fee_numerator += 1);
        fault("INFINITY_BIN_IDENTITY", &|p| {
            state(p).vault = state(p).manager.clone()
        });
        fault("INFINITY_BIN_CODE_DIGEST", &|p| {
            state(p).vault_code_sha256.clear()
        });
        fault("INFINITY_BIN_PARAMETERS", &|p| state(p).max_steps = 0);
        fault("INFINITY_BIN_KEY", &|p| p.pool_id.push('0'));
        fault("INFINITY_BIN_SOURCE", &|p| state(p).timestamp = u64::MAX);
        fault("INFINITY_BIN_U256", &|p| {
            state(p).protocol_fees1.0.set_bit(256, true)
        });
        fault("INFINITY_BIN_TREE_BUDGET", &|p| state(p).max_bins = 1);
        fault("INFINITY_BIN_DETACHED_ACTIVE", &|p| {
            state(p).detached_active.as_mut().unwrap().total_shares.0 += 1u8
        });
        fault("INFINITY_BIN_DETACHED_ACTIVE", &|p| {
            state(p).detached_active.as_mut().unwrap().id ^= 1
        });
        fault("INFINITY_BIN_ENTRY", &|p| {
            state(p).bins[0].total_shares = Amount::default()
        });
        fault("INFINITY_BIN_TREE_INCOMPLETE", &|p| {
            state(p).tree_level2.pop().unwrap();
        });
    }
    seen.report(15);
}

const MID: u32 = 1 << 23;

// Construct a single, funded active slot. Reserves, LP shares and all the
// other manager fields are independent of the fault introduced by the caller.
fn focused(rng: &mut Rng, hooked: bool) -> Pool {
    let mut pool = rng.pool(hooked, false);
    let s = state(&mut pool);
    s.bins.truncate(1);
    s.active_id = MID;
    s.bins[0].id = MID;
    s.bins[0].reserve0 = Amount(rng.amount(72) + 50_000u32);
    s.bins[0].reserve1 = Amount(rng.amount(75) + 50_000u32);
    s.app_reserve0 = Amount((BigUint::one() << 129usize) + rng.amount(240));
    s.app_reserve1 = Amount((BigUint::one() << 129usize) + rng.amount(240));
    rebuild(&mut pool);
    pool.validate().unwrap();
    pool
}

fn relocate(pool: &mut Pool, id: u32) {
    let s = state(pool);
    s.bin_step = 1;
    s.active_id = id;
    s.bins[0].id = id;
    rebuild(pool);
}

fn ledger_faults(rng: &mut Rng, seen: &mut Rejections, left: bool, out: bool) {
    let hooked = rng.bit();
    let pool = focused(rng, hooked);
    let request = BigUint::from(1_000 + rng.u32(20_000));
    let good = check(&pool, &request, left, out).unwrap();
    let fill = &good.fills[0];
    let mut short = pool.clone();
    let s = state(&mut short);
    let payout = if left {
        &mut s.app_reserve1
    } else {
        &mut s.app_reserve0
    };
    // This single shortage passes Pool::validate; it must still fail payment.
    payout.0 = &fill.amount_out.0 - 1u8;
    seen.expect(
        &short,
        &request,
        left,
        out,
        "INFINITY_BIN_APP_RESERVE_UNDERFLOW",
    );
    let mut full = pool.clone();
    let s = state(&mut full);
    let deposit = if left {
        &mut s.app_reserve0
    } else {
        &mut s.app_reserve1
    };
    deposit.0 = (BigUint::one() << 256usize) - &fill.amount_in.0;
    seen.expect(&full, &request, left, out, "AMOUNT_OVERFLOW");
    let code = "TRAVERSAL_BUDGET_EXHAUSTED";
    let (result, usage) = with_traversal_budget(0, || {
        invalid(&pool, &request, left, out, code);
        Ok(())
    })
    .unwrap();
    result.unwrap();
    assert!(usage.exhausted);
    seen.record(&pool, code);
    let code = "BUDGET_EXHAUSTED";
    with_traversal_deadline(Instant::now(), || invalid(&pool, &request, left, out, code));
    seen.record(&pool, code);
}

fn numeric_faults(rng: &mut Rng, seen: &mut Rejections, left: bool, out: bool) {
    let mut pool = focused(rng, false);
    let limit = BigUint::one() << 127usize;
    seen.expect(&pool, &BigUint::zero(), left, out, "INFINITY_BIN_INPUT");
    seen.expect(&pool, &limit, left, out, "INFINITY_BIN_INPUT");
    let demand = model::capacity(&pool, left, out) + 1u8;
    seen.expect(&pool, &demand, left, out, "INFINITY_BIN_OUT_OF_LIQUIDITY");
    // Add exactly one successor to make the same amount fillable.
    let s = state(&mut pool);
    let mut neighbor = s.bins[0].clone();
    neighbor.id = if left { MID - 1 } else { MID + 1 };
    neighbor.reserve0 = Amount(rng.amount(60) + 100u8);
    neighbor.reserve1 = Amount(rng.amount(65) + 100u8);
    neighbor.total_shares = Amount(rng.amount(240) + 1001u32);
    s.bins.insert(usize::from(!left), neighbor);
    s.max_steps = 2;
    rebuild(&mut pool);
    assert_eq!(check(&pool, &demand, left, out).unwrap().steps, 2);
    state(&mut pool).max_steps = 1;
    seen.expect(&pool, &demand, left, out, "INFINITY_BIN_STEP_BUDGET");

    let pool = focused(rng, true);
    for amount in [1u32, 7] {
        seen.expect(
            &pool,
            &amount.into(),
            left,
            false,
            "SINGLETON_HOOK_INPUT_TOO_SMALL",
        );
    }
    seen.expect(&pool, &8u32.into(), left, false, "INFINITY_BIN_ZERO_OUTPUT");
    // At unit price 19 - 7 - ceil(fee) = 11, the entire unspecified delta.
    seen.expect(
        &pool,
        &19u32.into(),
        left,
        false,
        "SINGLETON_HOOK_OUTPUT_TOO_SMALL",
    );
    assert_eq!(
        check(&pool, &20u32.into(), left, false)
            .unwrap()
            .swap
            .amount_out
            .0,
        BigUint::one()
    );
    seen.expect(&pool, &(&limit - 7u8), left, true, "INFINITY_BIN_INPUT");
    seen.expect(
        &pool,
        &((BigUint::one() << 256usize) - 1u8),
        left,
        true,
        "AMOUNT_OVERFLOW",
    );

    let mut far = pool.clone();
    let edge = if rng.bit() {
        1 + rng.u32(255)
    } else {
        0xfffffe - rng.u32(255)
    };
    relocate(&mut far, edge);
    seen.expect(&far, &100u32.into(), left, out, "INFINITY_BIN_PRICE_RANGE");

    // At price ~2^-29 an almost-full input reserve has low liquidity,
    // isolating the packed addition guard from the liquidity guards.
    let mut low = pool.clone();
    relocate(&mut low, MID - 200_000);
    state(&mut low).bins[0].reserve0.0 = (BigUint::one() << 128usize) - 1u8 - rng.u32(1000);
    let small = rng.amount(8);
    seen.expect(&low, &small, true, true, "INFINITY_BIN_RESERVE_OVERFLOW");
    let mut high = pool.clone();
    relocate(&mut high, MID + 200_000);
    state(&mut high).bins[0].reserve0.0 += BigUint::one() << 105usize;
    seen.expect(&high, &small, true, true, "INFINITY_BIN_LIQUIDITY_OVERFLOW");
    let mut capped = pool.clone();
    state(&mut capped).bins[0].reserve0.0 += BigUint::one() << 109usize;
    seen.expect(&capped, &small, true, true, "INFINITY_BIN_MAX_LIQUIDITY");
    let mut expensive = pool;
    relocate(&mut expensive, MID - 200_000);
    let large = (BigUint::one() << 99usize) + rng.amount(85);
    state(&mut expensive).bins[0].reserve1.0 += &large;
    seen.expect(&expensive, &large, true, true, "INFINITY_BIN_OUTPUT_WIDTH");
    relocate(&mut expensive, MID - 210_000);
    seen.expect(&expensive, &large, true, true, "INFINITY_BIN_AMOUNT_WIDTH");
}

// The Manager's negative input delta may equal int128.min. To isolate the
// post-hook +11 guard, buy most of the target at a low price, then tune the
// cost with a small, first, unit-price bin. One more unit in this bin and in
// the target changes the input by exactly one, leaving the second fill fixed.
fn signed_edges(rng: &mut Rng, seen: &mut Rejections) {
    let mut pool = focused(rng, true);
    let limit = BigUint::one() << 127usize;
    let low_id = MID - 200_000;
    relocate(&mut pool, low_id);
    let s = state(&mut pool);
    s.protocol_fee0 = 0;
    s.bins[0].reserve1.0 += BigUint::one() << 99usize;
    let price = model::price(low_id, 1).unwrap();
    let low_output = (((&limit - 7u8) * 983u32 / 1000u32 * price) >> 128usize) - 1u8;
    let low = check(&pool, &(&low_output - 7u8), true, true).unwrap();
    let adjustment = (&limit - low.swap.consumed_in.0) * 983u32 / 1000u32;
    let s = state(&mut pool);
    let mut first = s.bins[0].clone();
    first.id = MID;
    first.reserve0 = Amount(rng.amount(72));
    first.reserve1 = Amount(adjustment.clone());
    first.total_shares = Amount(rng.amount(245) + 1001u32);
    s.bins.push(first);
    s.active_id = MID;
    rebuild(&mut pool);
    let target = &low_output + adjustment - 7u8;
    assert_eq!(
        check(&pool, &target, true, true)
            .unwrap()
            .swap
            .consumed_in
            .0,
        limit
    );
    assert_eq!(
        check(&pool, &limit, true, false)
            .unwrap()
            .swap
            .consumed_in
            .0,
        limit
    );
    seen.expect(
        &pool,
        &(&limit + 1u8),
        true,
        false,
        "INFINITY_BIN_INT128_RANGE",
    );
    state(&mut pool).bins[1].reserve1.0 += 1u8;
    seen.expect(
        &pool,
        &(target + 1u8),
        true,
        true,
        "INFINITY_BIN_INT128_RANGE",
    );
}

#[test]
fn random_ledger_numeric_and_signed_boundaries() {
    calibrated();
    let mut rng = Rng::new(0x6a1e_2465_e920_2af2);
    let mut seen = Rejections::default();
    for _ in 0..24 {
        let left = rng.bit();
        let out = rng.bit();
        ledger_faults(&mut rng, &mut seen, left, out);
        numeric_faults(&mut rng, &mut seen, left, out);
        signed_edges(&mut rng, &mut seen);
    }
    seen.report(17);
}
